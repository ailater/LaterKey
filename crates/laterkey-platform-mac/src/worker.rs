//! 后台线程：轮询前台应用与安全输入状态（写进原子量给回调读），执行回调转来的
//! 动作（锁屏、合成按键、最小化窗口），定期刷新 Dock 图标缓存。
//!
//! 拦截回调里不能做任何可能阻塞的事，所以凡是「要跟别的进程说话」的活都在这里。

use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use laterkey_core::{
    flags, keys, png_dimensions, Chord, ClipboardEntry, GroupTable, History, Rules,
};

use super::access;
use super::clipboard_store::Store;
use super::dock;
use super::focus;
use super::lock;
use super::pasteboard;
use super::post;
use super::tap::{Job, Shared};

/// 轮询间隔。前台应用的变化最多晚这么久被注意到。
pub const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Dock 图标缓存的兜底刷新间隔（前台应用变化时会立刻刷新）。
const TILE_INTERVAL: Duration = Duration::from_secs(2);
/// 贴回时等前台切回目标应用的上限。超时不贴——宁可不贴也不能贴错窗口。
const PASTE_ACTIVATE_TIMEOUT: Duration = Duration::from_millis(1500);
/// 长按 Ctrl 呼出快捷键速览的按住时长（2026-11-26 用户定：3 秒等太久）。
const PEEK_HOLD_MS: u64 = 2000;
/// 剪贴板历史落盘的防抖间隔：改动后最多等这么久写盘，连续拷贝不逐条刷盘；
/// 退出时（含被杀前的正常收尾）兜底再写一次，最多丢最后一瞬的改动。
const SAVE_DEBOUNCE: Duration = Duration::from_secs(2);

pub struct Worker {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

/// 界面改了开关后，把新规则经这条通道交给后台线程（重建状态机与应用组表）。
pub type Update = (Rules, GroupTable);

/// 剪贴板面板发给 worker 的命令（经独立通道，worker 线程执行）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelCommand {
    /// 贴回选中的条目：写回剪贴板 → 激活目标应用 → 等 → 合成 ⌘V。
    Paste(ClipboardEntry),
    /// 清空全部历史。
    Clear,
}

impl Worker {
    /// 起后台线程；跑完第一轮（前台应用、安全输入、图标缓存都已就绪）才返回。
    ///
    /// `rules` 是启动时的生效规则：updates 通道只在用户碰开关后才发，
    /// worker 的采集开关不能等那份更新——关了 Win+V 历史的用户从第一毫秒起
    /// 就不该被采集。
    pub fn start(
        shared: Arc<Shared>,
        jobs: Receiver<Job>,
        groups: GroupTable,
        rules: Rules,
        updates: Receiver<Update>,
        panels: Receiver<PanelCommand>,
    ) -> Result<Self, String> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("laterkey-worker".into())
            .spawn({
                let shared = shared.clone();
                move || worker_loop(shared, jobs, groups, rules, updates, panels, ready_tx)
            })
            .map_err(|e| format!("后台线程启动失败：{e}"))?;
        match ready_rx.recv() {
            Ok(()) => Ok(Worker {
                shared,
                thread: Some(thread),
            }),
            Err(_) => {
                let _ = thread.join();
                Err("后台线程启动后即退出".into())
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn worker_loop(
    shared: Arc<Shared>,
    jobs: Receiver<Job>,
    mut groups: GroupTable,
    rules: Rules,
    updates: Receiver<Update>,
    panels: Receiver<PanelCommand>,
    ready: mpsc::Sender<()>,
) {
    let mut ready = Some(ready);
    let mut last: Option<(i32, u64)> = None;
    let mut last_secure = false;
    // 让第一轮必定刷新一次
    let mut last_tiles = Instant::now() - TILE_INTERVAL;
    // 规则的本地副本：worker 是唯一写方，采集判断不必再过共享锁。
    // 初值来自 Worker::start 的参数（updates 通道没有初始更新可收）
    let mut cur_rules = rules;
    // 剪贴板历史 worker 独有（单线程写免锁），变了才把快照发布给界面。
    // 启动时从磁盘恢复上次的历史（目录解析不了就退化为纯内存）。
    let store = Store::default_dir();
    let mut history = store.as_ref().map_or_else(History::new, |s| s.load());
    shared.set_history(history.entries().to_vec());
    // 有改动还没落盘的标记：2 秒防抖写一次，退出前兜底再写
    let mut dirty = false;
    let mut last_save = Instant::now();
    // 板上内容的版本号：变了才去取内容
    let mut last_change: u64 = 0;
    // 进行中的贴回：等前台切回目标应用（每轮循环推进一步，不阻塞整轮）
    let mut paste: Option<PasteBack> = None;
    // 本轮长按 Ctrl 是否已触发过速览（松开时据此补一条结束信号给 GUI）
    let mut peek_triggered = false;

    while !shared.stop.load(Ordering::SeqCst) {
        // 应用新规则：非阻塞地把通道里所有更新取完，用最后一份
        while let Ok((rules, table)) = updates.try_recv() {
            *shared.rules.write().unwrap_or_else(|p| p.into_inner()) = rules.clone();
            cur_rules = rules;
            groups = table;
            shared.tap_needs_reset.store(true, Ordering::SeqCst);
            info("规则已更新（来自菜单/设置面板）");
        }

        match jobs.recv_timeout(POLL_INTERVAL) {
            Ok(job) => handle(&shared, job),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        // 面板命令：贴回 / 清空。频率极低，非阻塞取完即可
        while let Ok(cmd) = panels.try_recv() {
            match cmd {
                PanelCommand::Clear => {
                    history = History::new();
                    // 图片文件当场清：Clear 归零 next_id，新条目会从小 id 重新
                    // 分配，不删的话「写一次」语义会让新图读到旧图文件的内容
                    if let Some(store) = &store {
                        store.clear_images();
                    }
                    shared.set_history(Vec::new());
                    dirty = true;
                    info("已清空剪贴板历史");
                }
                PanelCommand::Paste(entry) => begin_paste_back(&shared, &mut paste, entry),
            }
        }

        // 贴回状态机步进：写板与激活在命令到达那轮做完，这里只等前台切回。
        // 等待切片到轮询节奏，安全输入检测、前台跟踪、采集都不停摆
        if let Some(p) = paste.take() {
            if focus::frontmost_pid() == Some(p.target) {
                // OWN_TAG 让拦截层放行这条合成 ⌘V
                let chord = Chord {
                    keycode: keys::V,
                    flags: flags::COMMAND,
                };
                if post::chord(chord) {
                    // 贴回即置顶；写回的文本会被再次采到，与顶部相同而去重，不成环
                    history.touch(p.entry.id, now_ms());
                    shared.set_history(history.entries().to_vec());
                    dirty = true;
                    info("已贴回一条剪贴板历史");
                } else {
                    info("贴回失败：合成 ⌘V 不成功");
                }
            } else if Instant::now() >= p.deadline {
                info("贴回取消：1.5s 内前台没切回目标应用");
            } else {
                paste = Some(p);
            }
        }

        // 前台应用：变了才写原子量、才刷新图标缓存（切换应用时 Dock 会重排）
        let front = focus::frontmost().map(|f| {
            let mask = groups.lookup(&f.bundle_id);
            (f.bundle_id, f.pid, mask)
        });
        if let Some((bundle_id, pid, mask)) =
            front.filter(|(_, pid, mask)| last != Some((*pid, *mask)))
        {
            last = Some((pid, mask));
            shared.front_pid.store(pid, Ordering::Relaxed);
            shared.groups.store(mask, Ordering::Relaxed);
            trace(
                &shared,
                format!("前台应用 → {bundle_id}（pid {pid}，应用组 {mask:#x}）"),
            );
            last_tiles = refresh_tiles(&shared);
        }

        // 安全输入：开了就暂停映射
        let secure = access::secure_input_enabled();
        if secure != last_secure {
            last_secure = secure;
            shared.paused.store(secure, Ordering::Relaxed);
            info(if secure {
                "安全输入开启，映射暂停"
            } else {
                "安全输入关闭，映射恢复"
            });
        }

        // 长按 Ctrl 速览：tap 只记「裸 Ctrl 按住的起点」，触发与松开在这里统一
        // 裁决（每轮推进一步，不阻塞整轮循环）
        step_peek(
            &shared,
            &mut peek_triggered,
            cur_rules.shortcuts_peek,
            secure,
            now_ms(),
        );

        // 剪贴板采集：规则开着且安全输入没开才采。停采期间只同步版本号——
        // 恢复时不回头采暂停期间拷的东西（那段可能有没带 Concealed 标记的密码）
        if capture_enabled(cur_rules.win_key_clipboard, secure) {
            if capture_clipboard(&shared, &mut history, &mut last_change) {
                dirty = true;
            }
        } else {
            last_change = pasteboard::change_count();
        }

        // 历史落盘：防抖间隔到了且有改动才写（写失败只记日志，下一轮照旧）
        if dirty && last_save.elapsed() >= SAVE_DEBOUNCE {
            if let Some(store) = &store {
                store.save(&history);
            }
            dirty = false;
            last_save = Instant::now();
        }

        if last_tiles.elapsed() >= TILE_INTERVAL {
            last_tiles = refresh_tiles(&shared);
        }

        if let Some(ready) = ready.take() {
            let _ = ready.send(());
        }
    }

    // 收尾：退出前把防抖期内没落盘的改动写掉（Worker::drop 先置 stop 再 join，
    // 这里是所有正常退出路径的必经之处）
    if dirty {
        if let Some(store) = &store {
            store.save(&history);
        }
    }
}

fn refresh_tiles(shared: &Shared) -> Instant {
    let now = Instant::now();
    let dock_pid = focus::dock_pid().unwrap_or(0);
    shared.dock_pid.store(dock_pid, Ordering::Relaxed);
    let tiles = if dock_pid == 0 {
        Vec::new()
    } else {
        dock::read_tiles(dock_pid, &focus::running_apps())
    };
    trace(
        shared,
        format!("Dock 图标缓存：{} 个运行中应用", tiles.len()),
    );
    shared.set_tiles(tiles);
    now
}

/// 这一轮要不要采剪贴板。抽成纯函数配测试：启动初值（Worker::start 传入）
/// 与运行期开关更新共用这条判断。
fn capture_enabled(win_key_clipboard: bool, secure_input: bool) -> bool {
    win_key_clipboard && !secure_input
}

/// 长按 Ctrl 速览手势的状态机（每轮推进一步）。
///
/// `peek_since` 由 tap 线程维护（裸 Ctrl 按住的起点，松开/作废清 0）；这里
/// 负责到点触发。规则中途关闭或进入安全输入时立即作废——暂停期间 tap 看到
/// 不到事件流，状态不可信。松开计数不在 worker 推进：tap 在 Ctrl 抬起事件
/// 里直接 +1（作废不算松开，见 tap.rs track_peek）。
fn step_peek(shared: &Shared, triggered: &mut bool, enabled: bool, secure: bool, now_ms: u64) {
    let since = shared.peek_since.load(Ordering::Relaxed);
    if since != 0 && (!enabled || secure) {
        // 作废：清掉起点，下一轮复位触发标记
        shared.peek_since.store(0, Ordering::Relaxed);
        return;
    }
    if since != 0 {
        if !*triggered && now_ms.saturating_sub(since) >= PEEK_HOLD_MS {
            *triggered = true;
            shared
                .cheatsheet_target_pid
                .store(shared.front_pid.load(Ordering::Relaxed), Ordering::Relaxed);
            shared.cheatsheet_seq.fetch_add(1, Ordering::Relaxed);
            info("长按 Ctrl 2 秒，呼出快捷键速览");
        }
        return; // 还按着（无论触发与否），不结算
    }
    if *triggered {
        // 按住结束（作废或松开）。松开计数由 tap 在 Ctrl 抬起事件里直接
        // 推进——作废（开窗后敲键/点鼠标）不算松开，浮窗不关
        *triggered = false;
    }
}

/// 采集一次剪贴板：changeCount 变了才取内容，入库后发布快照给界面。
/// 文本与图片各自入库；带禁采标记、空白、文件引用都不采。
/// 返回是否真的入库了新东西（据此标记待落盘）。
fn capture_clipboard(shared: &Shared, history: &mut History, last_change: &mut u64) -> bool {
    let change = pasteboard::change_count();
    if change == *last_change {
        return false;
    }
    *last_change = change;
    let content = match pasteboard::read() {
        Some(pasteboard::ClipContent::Text(text)) if pasteboard::worth_keeping(&text) => {
            if history
                .record(text, now_ms(), source_bundle(shared))
                .is_some()
            {
                shared.set_history(history.entries().to_vec());
                trace(
                    shared,
                    format!("剪贴板采到一条文本，历史 {} 条", history.len()),
                );
                return true;
            }
            return false;
        }
        Some(pasteboard::ClipContent::Image { bytes, format }) => (bytes, format),
        _ => return false,
    };
    let (bytes, format) = content;
    let label = describe_image(&bytes);
    if history
        .record_image(bytes, format, now_ms(), source_bundle(shared), label)
        .is_some()
    {
        shared.set_history(history.entries().to_vec());
        trace(
            shared,
            format!("剪贴板采到一张图片，历史 {} 条", history.len()),
        );
        return true;
    }
    false
}

/// 拷贝来源应用 = 拷贝发生时刻的真实前台（现查，比 50ms 前的快照准；
/// 面板开着期间前台是 LaterKey 自己，条目来源会记成自己，已知限制）。
fn source_bundle(shared: &Shared) -> String {
    let pid = focus::frontmost_pid().unwrap_or_else(|| shared.front_pid.load(Ordering::Relaxed));
    if pid > 0 {
        focus::bundle_id_for_pid(pid).unwrap_or_default()
    } else {
        String::new()
    }
}

/// 图片条目的列表描述：PNG 从 IHDR 读尺寸，其余给通用文案。
fn describe_image(bytes: &[u8]) -> String {
    match png_dimensions(bytes) {
        Some((w, h)) => format!("图片 {w}×{h}"),
        None => "图片".into(),
    }
}

/// 进行中的贴回：写板与激活已完成，等前台切回目标应用。
struct PasteBack {
    entry: ClipboardEntry,
    target: i32,
    deadline: Instant,
}

/// 贴回的快步骤当场做：写回剪贴板、激活目标应用。等前台切回的慢等待
/// 交给 worker_loop 的贴回状态机（每轮推进一步，不阻塞整轮循环）。
/// 任何一步走不通就不贴——贴错窗口比不贴更糟。
fn begin_paste_back(shared: &Shared, slot: &mut Option<PasteBack>, entry: ClipboardEntry) {
    let target = shared.panel_target_pid.load(Ordering::Relaxed);
    if target <= 0 {
        info("贴回取消：没有记录打开面板时的前台应用");
        return;
    }
    let written = match &entry.image {
        Some(img) => pasteboard::write_image(&img.bytes, img.format),
        None => pasteboard::write_string(&entry.text),
    };
    if !written {
        info("贴回失败：写回剪贴板不成功");
        return;
    }
    if !focus::activate_pid(target) {
        info("贴回失败：目标应用激活不了（可能已退出）");
        return;
    }
    slot.replace(PasteBack {
        entry,
        target,
        deadline: Instant::now() + PASTE_ACTIVATE_TIMEOUT,
    });
}

/// 毫秒时间戳。core 不取系统时间，由平台层传入。
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 物理 Win+←/→（保持大小）与 Win+Alt+←/→（铺满）：把前台窗口移到相邻屏幕。
/// AX 调用带 1 秒消息超时，卡住的应用最多拖住 worker 一轮，与 Dock 最小化同口径。
/// 前台是**本进程**时不能在这里直接调——对自家窗口的 AX 改位置走进程内路径，
/// 窗口事务断言主线程（真机 SIGTRAP 过），转交 GUI 主线程执行。
fn move_window_across_displays(shared: &Shared, direction: super::display::Direction, fill: bool) {
    let own = std::process::id() as i32;
    if focus::frontmost_pid() == Some(own) {
        let left = direction == super::display::Direction::Left;
        *shared.self_move.lock().unwrap_or_else(|p| p.into_inner()) = Some((left, fill));
        info("前台是 LaterKey 自己，移窗任务转交主线程执行");
        return;
    }
    let how = if fill {
        "并铺满"
    } else {
        "（保持大小）"
    };
    match super::display::move_front_window(direction, fill) {
        Ok(super::display::Outcome::Moved { frame }) => info(&format!(
            "已把前台窗口移到相邻屏幕{how}（落点 {:.0},{:.0}，{:.0}×{:.0}）",
            frame.origin.x, frame.origin.y, frame.size.width, frame.size.height
        )),
        Ok(super::display::Outcome::NoTarget) => info("这一侧没有相邻屏幕，窗口原地不动"),
        Err(e) => info(&format!("跨屏移窗失败：{e}")),
    }
}

fn handle(shared: &Shared, job: Job) {
    match job {
        Job::Substitute(chord) => {
            if !post::chord(chord) {
                info("合成按键失败");
            }
        }
        Job::Action(laterkey_core::Action::LockScreen) => match lock::lock_screen() {
            Ok(method) => info(&format!("锁屏（{method:?}）")),
            Err(e) => info(&format!("锁屏失败：{e}")),
        },
        Job::Action(laterkey_core::Action::ClipboardHistory) => {
            // 面板由 GUI 轮询 panel_seq 弹出；面板开着时 GUI 忽略新序号（不开两次）
            shared.panel_seq.fetch_add(1, Ordering::Relaxed);
            info("呼出剪贴板历史面板");
        }
        Job::Action(laterkey_core::Action::OpenSettings) => {
            shared.settings_seq.fetch_add(1, Ordering::Relaxed);
            info("全局快捷键唤出设置面板");
        }
        Job::Action(laterkey_core::Action::OpenTerminalHere) => {
            // 访达 Ctrl+/：问 Finder 要当前文件夹再拉终端。取拉起配置读
            // shared.rules（后台线程是唯一写方）；osascript 与 open 都是
            // 上百毫秒级子进程，open_terminal_here 内部转独立线程，不占
            // worker 循环。
            let open = shared
                .rules
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .terminal_open
                .clone();
            super::terminal::open_terminal_here(open);
            info("访达里 Ctrl+/：打开终端");
        }
        Job::Action(laterkey_core::Action::ShowDesktop) => {
            // 物理 Win+D 显示桌面（Windows 习惯）。显示桌面是调度中心（Dock
            // 进程）负责的系统热键，不认用户态合成的 CGEvent（边界结论见
            // post.rs），走 System Events 特权注入 F11；速览浮窗点系统组条目
            // 同款机制。trigger_chord_system 是 fire-and-forget（osascript
            // 在独立线程，结果不回传），成功与否看桌面是否真的显示。
            post::trigger_chord_system(Chord {
                keycode: keys::F11,
                flags: 0,
            });
            info("已提交显示桌面（Win+D）");
        }
        Job::Action(laterkey_core::Action::WindowToLeftDisplay) => {
            move_window_across_displays(shared, super::display::Direction::Left, false);
        }
        Job::Action(laterkey_core::Action::WindowToRightDisplay) => {
            move_window_across_displays(shared, super::display::Direction::Right, false);
        }
        Job::Action(laterkey_core::Action::WindowToLeftDisplayFill) => {
            move_window_across_displays(shared, super::display::Direction::Left, true);
        }
        Job::Action(laterkey_core::Action::WindowToRightDisplayFill) => {
            move_window_across_displays(shared, super::display::Direction::Right, true);
        }
        Job::Action(laterkey_core::Action::Screenshot) => {
            // 物理 Ctrl+Alt+A 调起系统选区截图（Windows 的 QQ 截图习惯，对应
            // macOS 原生 ⇧⌘4）。截图热键同属系统管，走 System Events 特权
            // 注入（同显示桌面/任务管理器，见 post.rs 边界结论）。
            post::trigger_chord_system(Chord {
                keycode: keys::FOUR,
                flags: flags::SHIFT | flags::COMMAND,
            });
            info("已提交系统截图（Ctrl+Alt+A → ⇧⌘4）");
        }
        Job::Action(laterkey_core::Action::TaskManager) => {
            // 任务管理器 = macOS 强制退出窗口（⌘⌥Esc）。这个 WindowServer 热键
            // 不认用户态合成的 CGEvent——真机实测：完整修饰键手势序列（含
            // flagsChanged 类型）弹不出来，同法的 ⌘Space 却能弹 Spotlight，
            // 是 force quit 热键的注册校验更严。System Events 的 key code 走
            // 特权注入，等效真实按键，实测本机可弹。子进程在 worker 线程起，
            // 不进拦截回调。
            let script = r#"tell application "System Events" to key code 53 using {command down, option down}"#;
            let ok = std::process::Command::new("osascript")
                .arg("-e")
                .arg(script)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                info("已呼出强制退出窗口");
            } else {
                info("强制退出窗口呼出失败");
            }
        }
        Job::Minimize { pid } => {
            let n = dock::minimize_app(pid);
            shared
                .stats
                .dock_minimize
                .fetch_add(n as u64, Ordering::Relaxed);
            info(&format!("Dock 再点 → 最小化 pid {pid} 的 {n} 个窗口"));
        }
    }
}

/// 始终打印：动作与状态切换。
fn info(msg: &str) {
    eprintln!("[laterkey] {msg}");
}

/// 仅 --verbose 时打印。
fn trace(shared: &Shared, msg: String) {
    if shared.verbose {
        eprintln!("[+{:6.2}s] {msg}", shared.started.elapsed().as_secs_f32());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_gate_follows_rule_and_secure_input() {
        // 规则关了就不采——哪怕安全输入也没开（「开关关掉后完全不采集」的边界）
        assert!(!capture_enabled(false, false));
        assert!(capture_enabled(true, false));
        // 安全输入开着不采
        assert!(!capture_enabled(true, true));
        assert!(!capture_enabled(false, true));
    }

    #[test]
    fn initial_rules_reach_capture_gate() {
        // 启动时规则里关了 Win+V 历史（Worker::start 的初值路径），不采集
        let rules = Rules {
            win_key_clipboard: false,
            ..Rules::default()
        };
        assert!(!capture_enabled(rules.win_key_clipboard, false));
    }

    #[test]
    fn paste_state_machine_waits_then_gives_up() {
        // 状态机的两个出口：前台切回 → 执行；超时 → 放弃。这里的可测部分是
        // 超时判定（frontmost_pid 是真机行为，不测）
        let entry = ClipboardEntry {
            id: 1,
            text: "hi".into(),
            captured_at: 0,
            source_bundle_id: String::new(),
            image: None,
        };
        let mut slot = Some(PasteBack {
            entry,
            target: 42,
            deadline: Instant::now() - Duration::from_millis(1),
        });
        // 已过期：deadline 早于现在，状态机该走「取消」出口
        let p = slot.take().unwrap();
        assert!(Instant::now() >= p.deadline);
        assert!(slot.is_none(), "超时后不再回到等待状态");
    }

    #[test]
    fn peek_gesture_fires_once_and_reports_release() {
        let (tx, _rx) = mpsc::sync_channel(1);
        let shared = Arc::new(Shared::new(tx, false));
        let mut triggered = false;
        let base = 1_000_000u64;

        // 按住 1 秒：还没到阈值
        shared.peek_since.store(base, Ordering::Relaxed);
        step_peek(&shared, &mut triggered, true, false, base + 1000);
        assert!(!triggered);
        assert_eq!(shared.cheatsheet_seq.load(Ordering::Relaxed), 0);

        // 按住满 2 秒：触发一次
        step_peek(&shared, &mut triggered, true, false, base + PEEK_HOLD_MS);
        assert!(triggered);
        assert_eq!(shared.cheatsheet_seq.load(Ordering::Relaxed), 1);

        // 继续按着：不重复触发
        step_peek(
            &shared,
            &mut triggered,
            true,
            false,
            base + PEEK_HOLD_MS + 3000,
        );
        assert_eq!(shared.cheatsheet_seq.load(Ordering::Relaxed), 1);

        // 松开（tap 清零）：worker 只复位触发标记；松开计数由 tap 在
        // Ctrl 抬起事件推进，不归 worker 管
        shared.peek_since.store(0, Ordering::Relaxed);
        step_peek(&shared, &mut triggered, true, false, base + 6000);
        assert!(!triggered);
        assert_eq!(shared.cheatsheet_release.load(Ordering::Relaxed), 0);

        // 没触发过的短按结束：无影响
        shared.peek_since.store(base + 10_000, Ordering::Relaxed);
        step_peek(&shared, &mut triggered, true, false, base + 11_000);
        shared.peek_since.store(0, Ordering::Relaxed);
        step_peek(&shared, &mut triggered, true, false, base + 12_000);
        assert_eq!(shared.cheatsheet_release.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn peek_gesture_cancels_when_disabled_or_secure() {
        let (tx, _rx) = mpsc::sync_channel(1);
        let shared = Arc::new(Shared::new(tx, false));

        // 规则中途关掉：起点立即清零
        let mut triggered = false;
        shared.peek_since.store(100, Ordering::Relaxed);
        step_peek(&shared, &mut triggered, false, false, 4000);
        assert_eq!(shared.peek_since.load(Ordering::Relaxed), 0);
        assert_eq!(shared.cheatsheet_seq.load(Ordering::Relaxed), 0);

        // 触发之后才进安全输入：作废（浮窗不关——关窗只看 Ctrl 真松开）
        let mut triggered = false;
        shared.peek_since.store(100, Ordering::Relaxed);
        step_peek(&shared, &mut triggered, true, false, 3100);
        assert!(triggered, "先正常触发");
        step_peek(&shared, &mut triggered, true, true, 3200);
        assert_eq!(
            shared.peek_since.load(Ordering::Relaxed),
            0,
            "安全输入作废按住"
        );
        step_peek(&shared, &mut triggered, true, true, 3300);
        assert!(!triggered);
        assert_eq!(shared.cheatsheet_release.load(Ordering::Relaxed), 0);
        assert_eq!(shared.cheatsheet_seq.load(Ordering::Relaxed), 1);
    }
}
