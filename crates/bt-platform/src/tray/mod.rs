//! 托盘图标与菜单：显示、隐藏、退出、安装或移除文件管理器集成。
//!
//! Linux 走 StatusNotifierItem + DBusMenu，Windows 走 Shell_NotifyIcon；
//! 两者都只发命令，窗口显示与退出由界面线程执行。

use bt_core::BtError;
use crossbeam_channel::Receiver;

/// 托盘菜单命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    Show,
    Hide,
    Exit,
    InstallIntegration,
    UninstallIntegration,
}

/// 托盘菜单需要展示的状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrayMenuState {
    pub integration_installed: bool,
}

/// 已启动的托盘；Drop 时移除图标并释放平台资源。
pub trait TrayHandle: Send + Sync {
    /// 界面线程每帧轮询的菜单命令通道。
    fn commands(&self) -> Receiver<TrayCommand>;

    /// 托盘已启动但无法显示时的原因（例如缺少 StatusNotifierWatcher）。
    fn unavailable_reason(&self) -> Option<String> {
        None
    }
}

/// 启动托盘；平台缺能力时返回明确错误，界面继续运行但记录原因。
pub fn platform_tray(state: TrayMenuState) -> Result<Box<dyn TrayHandle>, BtError> {
    #[cfg(target_os = "linux")]
    {
        linux::start(state)
    }
    #[cfg(windows)]
    {
        windows::start(state)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = state;
        Err(crate::unsupported("系统托盘"))
    }
}

/// 从应用图标生成 32x32 托盘图标。
pub fn icon_rgba() -> (Vec<u8>, u32, u32) {
    const SIZE: u32 = 32;
    const APP_PNG: &[u8] = include_bytes!("../../../../packaging/windows/app.png");
    let icon = image::load_from_memory_with_format(APP_PNG, image::ImageFormat::Png)
        .expect("应用图标应是有效 PNG")
        .to_rgba8();
    let resized = image::imageops::resize(&icon, SIZE, SIZE, image::imageops::FilterType::Lanczos3);
    (resized.into_raw(), SIZE, SIZE)
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_matches_the_embedded_application_artwork() {
        let (pixels, width, height) = icon_rgba();
        assert_eq!(width, 32);
        assert_eq!(height, 32);
        assert_eq!(pixels.len(), 32 * 32 * 4);
        let center = ((16 * 32 + 16) * 4) as usize;
        assert_eq!(pixels[center + 3], 255);
        assert!(pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| { pixel[0] > 245 && pixel[1] > 245 && pixel[2] > 245 && pixel[3] == 255 }));
        let corner = 0usize;
        assert_eq!(pixels[corner + 3], 0);
        assert!(pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| { pixel[0] < 145 && pixel[1] > 185 && pixel[2] > 205 && pixel[3] == 255 }));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_runtime_tests {
    use super::*;

    #[test]
    #[ignore = "需要桌面会话的 D-Bus"]
    fn starts_and_owns_status_notifier_name() {
        let handle = platform_tray(TrayMenuState::default()).expect("托盘应能在会话总线上启动");
        std::thread::sleep(std::time::Duration::from_millis(500));
        let output = std::process::Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.freedesktop.DBus",
                "--object-path",
                "/org/freedesktop/DBus",
                "--method",
                "org.freedesktop.DBus.ListNames",
            ])
            .output()
            .expect("gdbus 应可用");
        let names = String::from_utf8_lossy(&output.stdout);
        assert!(names.contains("org.kde.StatusNotifierItem"), "{names}");
        drop(handle);
    }
}
