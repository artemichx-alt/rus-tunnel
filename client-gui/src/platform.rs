#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[cfg(target_os = "windows")]
#[link(name = "wininet")]
extern "system" {
    fn InternetSetOptionW(
        h_internet: isize,
        dw_option: u32,
        lp_buffer: *const std::ffi::c_void,
        dw_buffer_length: u32,
    ) -> i32;
}

#[cfg(target_os = "windows")]
fn notify_wininet() {
    unsafe {
        InternetSetOptionW(0, 39, std::ptr::null(), 0); // INTERNET_OPTION_SETTINGS_CHANGED
        InternetSetOptionW(0, 37, std::ptr::null(), 0); // INTERNET_OPTION_REFRESH
    }
}

pub fn set_system_proxy(enable: bool, http_addr: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
        if enable {
            if http_addr.trim().is_empty() {
                return Err("Укажите адрес HTTP-прокси (например 127.0.0.1:8080)".into());
            }
            run_reg(&["add", key, "/v", "ProxyEnable", "/t", "REG_DWORD", "/d", "1", "/f"])?;
            run_reg(&["add", key, "/v", "ProxyServer", "/t", "REG_SZ", "/d", http_addr.trim(), "/f"])?;
            run_reg(&[
                "add",
                key,
                "/v",
                "ProxyOverride",
                "/t",
                "REG_SZ",
                "/d",
                "localhost;127.*;10.*;172.16.*;192.168.*;<local>",
                "/f",
            ])?;
        } else {
            run_reg(&["add", key, "/v", "ProxyEnable", "/t", "REG_DWORD", "/d", "0", "/f"])?;
        }
        notify_wininet();
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (enable, http_addr);
        Err("Системный прокси в один клик поддерживается только на Windows".into())
    }
}

pub fn set_autostart(enable: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        if enable {
            let exe = std::env::current_exe()
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .to_string();
            let val = format!("\"{}\"", exe);
            run_reg(&["add", key, "/v", "RusTunnel", "/t", "REG_SZ", "/d", &val, "/f"])?;
        } else {
            let _ = run_reg(&["delete", key, "/v", "RusTunnel", "/f"]);
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = enable;
        Err("Автозапуск поддерживается только на Windows".into())
    }
}

#[cfg(target_os = "windows")]
fn run_reg(args: &[&str]) -> Result<(), String> {
    let status = std::process::Command::new("reg")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("reg.exe exited with {}", status))
    }
}
