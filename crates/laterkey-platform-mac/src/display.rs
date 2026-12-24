//! 跨屏移窗（物理 Win+←/→）：把前台应用的聚焦窗口整体搬到左/右相邻屏幕。
//!
//! 只挪聚焦窗口，不动应用的其他窗口（同 Windows 跨屏移动窗口的口径）。
//! 屏幕枚举走 CoreGraphics（CGGetActiveDisplayList + CGDisplayBounds）：
//! 它与 AX 的 AXPosition 同用「主显示器左上角为原点」的全局坐标，且无
//! 主线程限制——worker 线程拿不到 MainThreadMarker，NSScreen 用不了
//! （真机踩过：`NSScreen::screens` 要求 mtm 参数，见 Cargo.toml 依赖注释）。
//! 菜单栏高度从窗口服务器里 Dock 进程的主菜单窗口（layer 24）读，读不到
//! 按 0 算；程序坞不做避让——窗口居中落地，只有贴底才可能压住坞，可接受。
//!
//! 找目标屏幕按屏幕中心的 x 比较：中心在左边的就是「左侧屏幕」（取最近的一
//! 块），没有就原地不动。落点把窗口在目标屏可视区内居中，窗口比屏幕大时只
//! 缩不放，保证完整可见。

use std::ffi::{c_void, CStr};

use super::cf::{self, Cf};
use super::ffi::*;
use super::focus;
use super::geometry::{CGPoint, CGRect, CGSize};

/// 单次 AX 消息的超时（秒）。同 dock.rs 的口径。
const AX_TIMEOUT: f32 = 1.0;
/// 枚举屏幕数的上限。转接再多也不至于一块屏拖垮一次移动。
const MAX_DISPLAYS: usize = 8;
/// 主菜单窗口层（NSMainMenuWindowLevel）。菜单栏由 Dock 进程持有。
const MAIN_MENU_LAYER: i64 = 24;

/// 移动方向（按屏幕中心的 x 排）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
}

/// 一次移动的结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// 窗口已挪动
    Moved,
    /// 没有相邻屏幕可去（已在最边上，或只有一块屏幕）
    NoTarget,
}

/// 一块屏幕的两个矩形（全局坐标，原点在主显示器左上角）：
/// frame 用于判属与找邻居，visible（主屏扣掉菜单栏）用于落点夹取。
#[derive(Clone, Copy, Debug, PartialEq)]
struct ScreenRects {
    frame: CGRect,
    visible: CGRect,
}

impl ScreenRects {
    fn center_x(&self) -> f64 {
        self.frame.origin.x + self.frame.size.width / 2.0
    }
}

/// 把前台应用的聚焦窗口移到左/右相邻屏幕。跑在 worker 线程，不在拦截回调里。
pub fn move_front_window(direction: Direction) -> Result<Outcome, String> {
    let Some(pid) = focus::frontmost_pid() else {
        return Err("没有前台应用".into());
    };
    // SAFETY: 只是创建 AX 元素句柄
    let app = unsafe { Cf::owned(AXUIElementCreateApplication(pid)) };
    if app.is_null() {
        return Err(format!("创建 pid {pid} 的 AX 元素失败"));
    }
    // SAFETY: app 是有效的 AXUIElement
    unsafe { AXUIElementSetMessagingTimeout(app.0, AX_TIMEOUT) };
    // SAFETY: app 是有效的 AXUIElement
    let Some(window) = (unsafe { focused_window(app.0) }) else {
        return Err("前台应用没有可移动的窗口".into());
    };
    // window（Cf）存活到函数结束，下面的裸引用都由它保证有效
    let win = window.0;
    // SAFETY: win 是有效的 AXUIElement
    if unsafe { ax_bool(win, c"AXFullScreen") } == Some(true) {
        return Err("窗口是全屏，先退出全屏再移动".into());
    }
    // SAFETY: win 是有效的 AXUIElement
    let (Some(position), Some(size)) = (unsafe { ax_point(win, c"AXPosition") }, unsafe {
        ax_size(win, c"AXSize")
    }) else {
        return Err("读不到窗口的位置或大小".into());
    };
    let current = CGRect {
        origin: position,
        size,
    };

    let Some(screens) = screens_in_ax_coords() else {
        return Err("读不到屏幕列表".into());
    };
    let Some(from) = screen_containing(&screens, current) else {
        return Err("窗口中心不在任何屏幕上（虚拟桌面或台前调度？）".into());
    };
    let Some(target) = neighbor(&screens, from, direction) else {
        return Ok(Outcome::NoTarget);
    };
    let landing = landing_frame(current, screens[target].visible);

    // 先改大小再挪位置：窗口比目标屏大时，先缩再移不会有一瞬间超出屏幕
    if landing.size != current.size {
        // SAFETY: win 是有效的 AXUIElement
        let err = unsafe { ax_set_size(win, landing.size) };
        if err != 0 {
            return Err(format!("设置窗口大小失败（AX 错误码 {err}）"));
        }
    }
    // SAFETY: win 是有效的 AXUIElement
    let err = unsafe { ax_set_point(win, c"AXPosition", landing.origin) };
    if err != 0 {
        // 全屏/台前调度等状态下系统拒绝改位置；大小已改不回滚，下次移动会校正
        return Err(format!("设置窗口位置失败（AX 错误码 {err}）"));
    }
    Ok(Outcome::Moved)
}

/// 前台应用的聚焦窗口：AXFocusedWindow → AXMainWindow → 第一个窗口。
/// 返回独立持有的引用（Cf），调用方持有期间元素有效。
///
/// # Safety
///
/// `app` 必须是有效的 AXUIElement。
unsafe fn focused_window(app: AXUIElementRef) -> Option<Cf> {
    for attr in [c"AXFocusedWindow", c"AXMainWindow"] {
        // SAFETY: app 是有效的 AXUIElement
        let w = unsafe { ax_attr(app, attr) };
        if w.as_ref().is_some_and(|w| !w.is_null()) {
            return w;
        }
    }
    // SAFETY: app 是有效的 AXUIElement
    let windows = unsafe { ax_attr(app, c"AXWindows") }?;
    let windows = windows.as_cf();
    if !unsafe { cf::is_array(windows) } || unsafe { CFArrayGetCount(windows) } == 0 {
        return None;
    }
    // SAFETY: 第一个元素由 windows 持有，存活到函数结束
    let first = unsafe { CFArrayGetValueAtIndex(windows, 0) } as AXUIElementRef;
    if first.is_null() {
        return None;
    }
    // SAFETY: first 是别人持有的对象，这里 retain 一份独立引用
    Some(unsafe { Cf::owned(CFRetain(first) as *mut c_void) })
}

/// 枚举全部屏幕。frame 来自 CGDisplayBounds（左上原点全局坐标，与 AX 一致，
/// 换算都省了）；主屏的 visible 扣掉菜单栏。
fn screens_in_ax_coords() -> Option<Vec<ScreenRects>> {
    let mut ids = [0u32; MAX_DISPLAYS];
    let mut count = 0u32;
    // SAFETY: 数组容量与传入上限一致
    let err = unsafe { CGGetActiveDisplayList(MAX_DISPLAYS as u32, ids.as_mut_ptr(), &mut count) };
    if err != 0 || count == 0 {
        return None;
    }
    let menu_bar = menu_bar_height();
    let mut out = Vec::new();
    for &id in &ids[..count as usize] {
        // SAFETY: id 来自枚举结果，此刻仍然有效
        let frame = unsafe { CGDisplayBounds(id) };
        if frame.size.width <= 0.0 || frame.size.height <= 0.0 {
            continue;
        }
        // 主屏 = 原点 (0,0)；菜单栏只在主屏避让（副屏是否带菜单栏随
        // 「显示器各自有独立空间」设置变化，多留 25pt 意义不大）
        let top = if frame.origin.x == 0.0 && frame.origin.y == 0.0 {
            frame.origin.y + menu_bar
        } else {
            frame.origin.y
        };
        let height = frame.origin.y + frame.size.height - top;
        if height <= 0.0 {
            continue;
        }
        out.push(ScreenRects {
            frame,
            visible: CGRect::new(frame.origin.x, top, frame.size.width, height),
        });
    }
    (!out.is_empty()).then_some(out)
}

/// 菜单栏高度（点）：窗口服务器里 Dock 进程持有的主菜单窗口（layer 24）。
/// 读不到（分屏应用、查询失败）按 0 算——落点最多顶到屏幕上缘，不影响可用性。
fn menu_bar_height() -> f64 {
    let Some(dock_pid) = focus::dock_pid() else {
        return 0.0;
    };
    // SAFETY: 只读查询；返回的数组带一个引用，交给 Cf 释放
    let list =
        unsafe { Cf::owned(CGWindowListCopyWindowInfo(LIST_ON_SCREEN_ONLY, 0) as *mut c_void) };
    if list.is_null() {
        return 0.0;
    }
    let list = list.as_cf();
    // SAFETY: list 是有效的 CFArray，存活到函数结束
    unsafe {
        for i in 0..CFArrayGetCount(list) {
            let dict = CFArrayGetValueAtIndex(list, i);
            if dict.is_null() || !cf::is_dictionary(dict) {
                continue;
            }
            let (Some(layer), Some(owner)) = (
                cf::dict_get(dict, kCGWindowLayer).and_then(|v| cf::number_to_i64(v)),
                cf::dict_get(dict, kCGWindowOwnerPID).and_then(|v| cf::number_to_i64(v)),
            ) else {
                continue;
            };
            if layer != MAIN_MENU_LAYER || owner != dock_pid as i64 {
                continue;
            }
            if let Some(v) = cf::dict_get(dict, kCGWindowBounds) {
                let mut rect = CGRect::default();
                if CGRectMakeWithDictionaryRepresentation(v, &mut rect) {
                    return rect.size.height;
                }
            }
        }
    }
    0.0
}

/// 窗口中心落在哪块屏幕上；中心跨屏（罕见）时退回看左上角。
fn screen_containing(screens: &[ScreenRects], window: CGRect) -> Option<usize> {
    let center = CGPoint {
        x: window.origin.x + window.size.width / 2.0,
        y: window.origin.y + window.size.height / 2.0,
    };
    screens
        .iter()
        .position(|s| s.frame.contains(center))
        .or_else(|| screens.iter().position(|s| s.frame.contains(window.origin)))
}

/// 找左/右相邻屏幕：中心在当前屏左侧（右侧）的候选里取最近的一块。
fn neighbor(screens: &[ScreenRects], current: usize, direction: Direction) -> Option<usize> {
    let here = screens[current].center_x();
    let mut best: Option<(usize, f64)> = None;
    for (i, s) in screens.iter().enumerate() {
        if i == current {
            continue;
        }
        let dist = s.center_x() - here;
        let on_the_way = match direction {
            Direction::Left => dist < 0.0,
            Direction::Right => dist > 0.0,
        };
        if !on_the_way {
            continue;
        }
        let nearer = match best {
            None => true,
            Some((_, best_dist)) => dist.abs() < best_dist.abs(),
        };
        if nearer {
            best = Some((i, dist));
        }
    }
    best.map(|(i, _)| i)
}

/// 落点：窗口在目标屏可视区内居中；比屏幕大只缩不放，保证完整可见。
fn landing_frame(window: CGRect, visible: CGRect) -> CGRect {
    let width = window.size.width.min(visible.size.width);
    let height = window.size.height.min(visible.size.height);
    let x = visible.origin.x + ((visible.size.width - width) / 2.0).max(0.0);
    let y = visible.origin.y + ((visible.size.height - height) / 2.0).max(0.0);
    CGRect::new(x, y, width, height)
}

// ---------------------------------------------------------------- AX 小工具

/// 读一个属性，返回带引用计数的值（与 dock.rs 同款，模块私有）。
///
/// # Safety
///
/// `element` 必须是有效的 AXUIElement。
unsafe fn ax_attr(element: AXUIElementRef, attr: &CStr) -> Option<Cf> {
    let name = cf::cfstr(attr);
    let mut value: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(element, name.as_cf(), &mut value);
    if err != 0 || value.is_null() {
        return None;
    }
    // Copy 系列返回值带一个引用，交给 Cf 释放
    Some(unsafe { Cf::owned(value as *mut c_void) })
}

/// # Safety
///
/// `element` 必须是有效的 AXUIElement。
unsafe fn ax_bool(element: AXUIElementRef, attr: &CStr) -> Option<bool> {
    let v = unsafe { ax_attr(element, attr)? };
    cf::is_boolean(v.as_cf()).then(|| CFBooleanGetValue(v.as_cf()))
}

/// 读一个 CGPoint 型的 AXValue 属性。
///
/// # Safety
///
/// `element` 必须是有效的 AXUIElement。
unsafe fn ax_point(element: AXUIElementRef, attr: &CStr) -> Option<CGPoint> {
    let v = unsafe { ax_attr(element, attr)? };
    if CFGetTypeID(v.as_cf()) != AXValueGetTypeID() {
        return None;
    }
    let mut point = CGPoint::default();
    // SAFETY: v 是有效的 AXValueRef，point 与 kAXValueCGPointType 布局一致
    let ok = unsafe {
        AXValueGetValue(
            v.0,
            AX_VALUE_CGPOINT,
            &mut point as *mut CGPoint as *mut c_void,
        )
    };
    ok.then_some(point)
}

/// 读一个 CGSize 型的 AXValue 属性。
///
/// # Safety
///
/// `element` 必须是有效的 AXUIElement。
unsafe fn ax_size(element: AXUIElementRef, attr: &CStr) -> Option<CGSize> {
    let v = unsafe { ax_attr(element, attr)? };
    if CFGetTypeID(v.as_cf()) != AXValueGetTypeID() {
        return None;
    }
    let mut size = CGSize::default();
    // SAFETY: v 是有效的 AXValueRef，size 与 kAXValueCGSizeType 布局一致
    let ok = unsafe {
        AXValueGetValue(
            v.0,
            AX_VALUE_CGSIZE,
            &mut size as *mut CGSize as *mut c_void,
        )
    };
    ok.then_some(size)
}

/// 写一个 CGPoint 型的 AXValue 属性，返回 AX 错误码。
///
/// # Safety
///
/// `element` 必须是有效的 AXUIElement。
unsafe fn ax_set_point(element: AXUIElementRef, attr: &CStr, point: CGPoint) -> i32 {
    // SAFETY: element 是有效的 AXUIElement，point 与 kAXValueCGPointType 布局一致
    unsafe {
        ax_set_value(
            element,
            attr,
            AX_VALUE_CGPOINT,
            &point as *const CGPoint as *const c_void,
        )
    }
}

/// 写 AXSize 属性，返回 AX 错误码。
///
/// # Safety
///
/// `element` 必须是有效的 AXUIElement。
unsafe fn ax_set_size(element: AXUIElementRef, size: CGSize) -> i32 {
    // SAFETY: element 是有效的 AXUIElement，size 与 kAXValueCGSizeType 布局一致
    unsafe {
        ax_set_value(
            element,
            c"AXSize",
            AX_VALUE_CGSIZE,
            &size as *const CGSize as *const c_void,
        )
    }
}

/// # Safety
///
/// `element` 必须是有效的 AXUIElement，`value_ptr` 指向 `the_type` 对应布局的值。
unsafe fn ax_set_value(
    element: AXUIElementRef,
    attr: &CStr,
    the_type: u32,
    value_ptr: *const c_void,
) -> i32 {
    // SAFETY: value_ptr 指向与 the_type 匹配的值
    let value = unsafe { AXValueCreate(the_type, value_ptr) };
    if value.is_null() {
        return -1;
    }
    let name = cf::cfstr(attr);
    // 返回的 AXValueRef 带一个引用，交给 Cf 释放
    // SAFETY: value 是有效的 AXValueRef
    let _keep = unsafe { Cf::owned(value) };
    // SAFETY: element 与 value 都是有效引用
    unsafe { AXUIElementSetAttributeValue(element, name.as_cf(), value as CFTypeRef) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rects(specs: &[(f64, f64, f64, f64)]) -> Vec<ScreenRects> {
        specs
            .iter()
            .map(|&(x, y, w, h)| ScreenRects {
                frame: CGRect::new(x, y, w, h),
                visible: CGRect::new(x, y, w, h),
            })
            .collect()
    }

    #[test]
    fn window_is_found_on_the_screen_holding_its_center() {
        // 两块横排屏幕：主屏 0..1512，副屏 1512..3552
        let screens = rects(&[(0.0, 0.0, 1512.0, 982.0), (1512.0, 0.0, 2040.0, 1080.0)]);
        // 中心在主屏
        let win = CGRect::new(100.0, 100.0, 800.0, 600.0);
        assert_eq!(screen_containing(&screens, win), Some(0));
        // 中心在副屏（哪怕左上角还在主屏）
        let win = CGRect::new(1400.0, 100.0, 800.0, 600.0);
        assert_eq!(screen_containing(&screens, win), Some(1));
        // 中心不落屏（窗口大半挂在屏幕下缘外）：退回左上角归属
        let win = CGRect::new(100.0, 900.0, 800.0, 600.0);
        assert_eq!(screen_containing(&screens, win), Some(0));
        // 完全出界
        let win = CGRect::new(-2000.0, 100.0, 800.0, 600.0);
        assert_eq!(screen_containing(&screens, win), None);
    }

    #[test]
    fn neighbor_picks_the_nearest_screen_on_that_side() {
        // 三块横排屏幕，宽度不一
        let screens = rects(&[
            (0.0, 0.0, 1512.0, 982.0),
            (1512.0, 0.0, 2040.0, 1080.0),
            (3552.0, 0.0, 1920.0, 1080.0),
        ]);
        assert_eq!(neighbor(&screens, 1, Direction::Left), Some(0));
        assert_eq!(neighbor(&screens, 1, Direction::Right), Some(2));
        // 最边上没有更远的屏幕
        assert_eq!(neighbor(&screens, 0, Direction::Left), None);
        assert_eq!(neighbor(&screens, 2, Direction::Right), None);
        // 上下堆叠的两块屏：左右方向都找不到
        let stacked = rects(&[(0.0, 0.0, 1512.0, 982.0), (0.0, 982.0, 1512.0, 982.0)]);
        assert_eq!(neighbor(&stacked, 0, Direction::Left), None);
        assert_eq!(neighbor(&stacked, 0, Direction::Right), None);
    }

    #[test]
    fn landing_centers_and_clamps_into_visible_area() {
        // 常规：窗口比屏幕小，居中（可视区 y 从 25 起：扣掉了菜单栏）
        let win = CGRect::new(0.0, 0.0, 800.0, 600.0);
        let visible = CGRect::new(0.0, 25.0, 1512.0, 957.0);
        assert_eq!(
            landing_frame(win, visible),
            CGRect::new(356.0, 203.5, 800.0, 600.0)
        );
        // 窗口比屏幕宽：只缩不放，贴住左边界
        let win = CGRect::new(0.0, 0.0, 2040.0, 600.0);
        let visible = CGRect::new(0.0, 25.0, 1512.0, 957.0);
        assert_eq!(
            landing_frame(win, visible),
            CGRect::new(0.0, 203.5, 1512.0, 600.0)
        );
        // 目标屏坐标不从 0 开始（副屏在右边）
        let win = CGRect::new(100.0, 0.0, 800.0, 600.0);
        let visible = CGRect::new(1512.0, 25.0, 2040.0, 1055.0);
        assert_eq!(
            landing_frame(win, visible),
            CGRect::new(2132.0, 252.5, 800.0, 600.0)
        );
    }

    /// 真机端到端：打印屏幕布局与菜单栏高度，把前台窗口移到右侧屏幕再移回来。
    /// 窗口会有一次真实挪动。
    ///   LATERKEY_TEST_E2E=1 cargo test -p laterkey-platform-mac move_front_window_real -- --ignored --nocapture
    #[test]
    #[ignore = "真机：需要辅助功能权限与至少两块屏幕，需 LATERKEY_TEST_E2E=1"]
    fn move_front_window_real() {
        if std::env::var("LATERKEY_TEST_E2E").as_deref() != Ok("1") {
            eprintln!("跳过：需 LATERKEY_TEST_E2E=1");
            return;
        }
        assert!(super::super::access::ax_trusted(), "需要辅助功能权限");
        eprintln!(
            "屏幕布局：{:?}\n菜单栏高度：{}",
            screens_in_ax_coords(),
            menu_bar_height()
        );
        let right = move_front_window(Direction::Right);
        eprintln!("移到右屏：{right:?}");
        std::thread::sleep(std::time::Duration::from_millis(300));
        let back = move_front_window(Direction::Left);
        eprintln!("移回左屏：{back:?}");
        assert!(matches!(right, Ok(Outcome::Moved) | Ok(Outcome::NoTarget)));
        assert!(matches!(back, Ok(Outcome::Moved) | Ok(Outcome::NoTarget)));
    }
}
