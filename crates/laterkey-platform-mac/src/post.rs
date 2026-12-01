//! 合成按键：单键替换（F5 → ⌘R）与锁屏兜底用。
//!
//! 事件打上 OWN_TAG 再投递到 HID 层：这样它们和真实按键走同一条路（系统快捷键
//! 也认），而拦截回调看到标记就原样放行，不会再进一次状态机。

use std::sync::OnceLock;

use laterkey_core::Chord;

use super::cf::Cf;
use super::ffi::*;

/// "LKEY"
pub const OWN_TAG: i64 = 0x4C4B_4559;

static SOURCE: OnceLock<usize> = OnceLock::new();

fn source() -> CGEventSourceRef {
    *SOURCE.get_or_init(|| {
        // SAFETY: 只是创建事件源
        unsafe {
            let src = CGEventSourceCreate(SOURCE_STATE_HID);
            if !src.is_null() {
                // 默认 0.25s：投递后本地硬件事件会被延迟，对紧跟其后的真实按键有影响
                CGEventSourceSetLocalEventsSuppressionInterval(src, 0.0);
            }
            src as usize
        }
    }) as CGEventSourceRef
}

/// 从速览浮窗点击快捷键时执行一组合成按键：先激活开窗时记录的原应用。
/// 与其他合成事件共用 HID source、OWN_TAG 和零 suppression interval。
pub fn trigger_chord(target_pid: i32, chord: Chord) -> bool {
    if target_pid > 0 {
        super::focus::activate_pid(target_pid);
    }
    chord_impl(chord.keycode, chord.flags)
}

fn chord_impl(keycode: i64, flags: u64) -> bool {
    // SAFETY: 事件源进程存活期内有效；创建出的事件归 Cf 所有
    unsafe {
        let down = Cf::owned(CGEventCreateKeyboardEvent(source(), keycode as u16, true));
        let up = Cf::owned(CGEventCreateKeyboardEvent(source(), keycode as u16, false));
        if down.is_null() || up.is_null() {
            return false;
        }
        for ev in [&down, &up] {
            CGEventSetFlags(ev.0, flags);
            CGEventSetIntegerValueField(ev.0, FIELD_USER_DATA, OWN_TAG);
        }
        CGEventPost(TAP_HID, down.0);
        CGEventPost(TAP_HID, up.0);
        true
    }
}

/// 系统区快捷键（速览浮窗点系统组条目）用 System Events 特权注入执行。
/// Dock 负责的一类系统热键（显示桌面/调度中心/启动台等）不认用户态合成的
/// CGEvent——真机实测 HID 层投递与 pid 直投 Dock 都不响应，⌘⌥Esc 同类
/// （2026-11-24/27 两次实测）；System Events 的 key code 等效真实按键，
/// 这类热键全都认。普通应用菜单快捷键不要走这里，走 trigger_chord。
/// osascript 要花上百毫秒，放独立线程，不卡点击回调所在的 UI 帧。
pub fn trigger_chord_system(chord: Chord) -> bool {
    std::thread::spawn(move || {
        wait_modifiers_released();
        let mut mods = String::new();
        if chord.flags & laterkey_core::flags::SHIFT != 0 {
            mods.push_str("shift down, ");
        }
        if chord.flags & laterkey_core::flags::CONTROL != 0 {
            mods.push_str("control down, ");
        }
        if chord.flags & laterkey_core::flags::ALTERNATE != 0 {
            mods.push_str("option down, ");
        }
        if chord.flags & laterkey_core::flags::COMMAND != 0 {
            mods.push_str("command down, ");
        }
        let script = if mods.is_empty() {
            format!(
                "tell application \"System Events\" to key code {}",
                chord.keycode
            )
        } else {
            format!(
                "tell application \"System Events\" to key code {} using {{{}}}",
                chord.keycode,
                &mods[..mods.len() - 2]
            )
        };
        let _ = std::process::Command::new("osascript")
            .arg("-e")
            .arg(script)
            .status();
    });
    true
}

/// 注入系统热键前等物理修饰键全部松开。
///
/// 动作链路里注入发生在按下的瞬间，osascript 起子进程又要一两百毫秒——那
/// 会儿用户的手指多半还按着触发键（比如 Ctrl+Alt+A 的 ⌃⌥）。合成 ⇧⌘4 叠上
/// 物理 ⌃⌥，系统热键精确匹配就落空了（真机实测「按很多次才生效一次」）。
/// 速览浮窗点系统组条目时修饰键本来就没按，首轮轮询即出。
fn wait_modifiers_released() {
    wait_until(
        1500,
        || unsafe { CGEventSourceFlagsState(SOURCE_STATE_HID) } & laterkey_core::flags::ANY_MODIFIER == 0,
    );
}

/// 每 20ms 轮询一次 pred，成立即返回 true；超过 timeout_ms 放行返回 false
/// （宁可不完美也不无限等）。
fn wait_until(timeout_ms: u64, pred: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        if pred() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// 投递一组合成按键（按下 + 松开）。返回是否投递成功。
/// 事件由 Cf（RAII）接管，任何提前返回都不会泄漏或双释放。
pub fn chord(chord: Chord) -> bool {
    chord_impl(chord.keycode, chord.flags)
}

/// 投递一条修饰键 flagsChanged 事件：退出前复位系统修饰键状态用。
/// 进程退出时若 Ctrl 已被改写成 ⌘ 且还按着，系统需要一条「⌘ 抬起」，
/// 否则真实 Ctrl 的抬起不再被改写，系统就卡在 ⌘ 按下（卡键）。
pub fn flags_changed(chord: Chord) -> bool {
    // SAFETY: 事件源进程存活期内有效；创建出的事件归 Cf 所有
    unsafe {
        let ev = Cf::owned(CGEventCreateKeyboardEvent(
            source(),
            chord.keycode as u16,
            false,
        ));
        if ev.is_null() {
            return false;
        }
        CGEventSetType(ev.0, EVENT_FLAGS_CHANGED);
        CGEventSetFlags(ev.0, chord.flags);
        CGEventSetIntegerValueField(ev.0, FIELD_USER_DATA, OWN_TAG);
        CGEventPost(TAP_HID, ev.0);
        true
    }
}

/// 系统当前记录的修饰键状态（HID 层）。自测用。
#[cfg(test)]
pub fn hid_flags_state() -> u64 {
    unsafe { CGEventSourceFlagsState(SOURCE_STATE_HID) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::null_mut;

    /// 只构造、不投递：验证合成事件的键码与标志位读出来是写入的值。
    #[test]
    fn synthetic_event_carries_what_we_set() {
        // SAFETY: 不投递，仅在本进程内读写
        unsafe {
            let ev = CGEventCreateKeyboardEvent(null_mut(), 0x0F, true);
            assert!(!ev.is_null());
            CGEventSetFlags(ev, laterkey_core::flags::COMMAND);
            CGEventSetIntegerValueField(ev, FIELD_USER_DATA, OWN_TAG);
            assert_eq!(CGEventGetIntegerValueField(ev, FIELD_KEYCODE), 0x0F);
            assert_eq!(
                CGEventGetFlags(ev) & laterkey_core::flags::ANY_MODIFIER,
                laterkey_core::flags::COMMAND
            );
            assert_eq!(CGEventGetIntegerValueField(ev, FIELD_USER_DATA), OWN_TAG);
            CFRelease(ev);
        }
    }

    #[test]
    fn wait_until_polls_until_pred_holds() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        // 立即成立：不等待
        let start = std::time::Instant::now();
        assert!(wait_until(1000, || true));
        assert!(start.elapsed() < std::time::Duration::from_millis(50));

        // 第 3 次轮询才成立：等到位即回
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        assert!(wait_until(1000, move || c.fetch_add(1, Ordering::Relaxed) >= 2));

        // 永不成立：超时放行返回 false（用短超时验证，不拖测试）
        let start = std::time::Instant::now();
        assert!(!wait_until(80, || false));
        assert!(
            start.elapsed() >= std::time::Duration::from_millis(80),
            "应等满超时"
        );
        assert!(start.elapsed() < std::time::Duration::from_millis(2000));
    }
}
