//! WP-05：Windows 开机自启（登录时启动）。
//!
//! 通过 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 注册表项实现，
//! 值为当前可执行文件路径。仅操作当前用户的 HKCU，不写注册表其他位置。

use std::path::PathBuf;

use winreg::enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_BINARY};
use winreg::{RegKey, RegValue};

/// 自启动注册表键路径（当前用户）。
pub(crate) const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Windows 任务管理器「启动应用」审批状态键路径（当前用户）。
pub(crate) const STARTUP_APPROVED_RUN_KEY_PATH: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
/// 本应用在 Run 键中的值名。
pub(crate) const RUN_VALUE_NAME: &str = "KiteMail";

/// 解析 `StartupApproved\Run` 二进制值的首字节：
/// `0x02` / `0x06` 表示启用，`0x03` / `0x07` 表示已被任务管理器禁用。
fn is_startup_approved_enabled(bytes: &[u8]) -> bool {
    match bytes.first().copied() {
        Some(0x02 | 0x06) => true,
        Some(0x03 | 0x07) => false,
        Some(b) => b & 1 == 0,
        None => true,
    }
}

/// 写入 Run 键的命令行：带引号的当前可执行文件路径。
pub(crate) fn autostart_command() -> Option<String> {
    let exe: PathBuf = std::env::current_exe().ok()?;
    Some(format!("\"{}\"", exe.display()))
}

/// 从 Run 键命令行提取可执行文件路径（支持 `"C:\path\app.exe" --arg` 或无引号路径）。
fn extract_exe_path_from_command(raw_cmd: &str) -> Option<&str> {
    let trimmed = raw_cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let inner = rest[..end].trim();
        return (!inner.is_empty()).then_some(inner);
    }
    // 无引号但可能带参数（如 `C:\dir\kitemail.exe --minimized`）或整串就是路径。
    if std::path::Path::new(trimmed).is_file() {
        return Some(trimmed);
    }
    trimmed.split_whitespace().next()
}

fn normalize_windows_path(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    stripped.replace('/', "\\").to_ascii_lowercase()
}

fn command_matches_exe(raw_cmd: &str, exe: &std::path::Path) -> bool {
    let Some(cmd_exe) = extract_exe_path_from_command(raw_cmd) else {
        return false;
    };
    normalize_windows_path(std::path::Path::new(cmd_exe)) == normalize_windows_path(exe)
}

/// 当前是否已启用开机自启（Run 键中存在本应用值、指向当前 `current_exe()`，且未被 `StartupApproved\Run` 禁用）。
pub(crate) fn is_autostart_enabled() -> bool {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    // 只读打开：键或值不存在即未启用，不创建任何内容。
    let Ok(run_key) = hkcu.open_subkey_with_flags(RUN_KEY_PATH, KEY_QUERY_VALUE) else {
        return false;
    };
    let Ok(raw_cmd) = run_key.get_value::<String, _>(RUN_VALUE_NAME) else {
        return false;
    };
    let Ok(current_exe) = std::env::current_exe() else {
        return false;
    };
    if !command_matches_exe(&raw_cmd, &current_exe) {
        return false;
    }
    if let Ok(approved_key) =
        hkcu.open_subkey_with_flags(STARTUP_APPROVED_RUN_KEY_PATH, KEY_QUERY_VALUE)
    {
        if let Ok(val) = approved_key.get_raw_value(RUN_VALUE_NAME) {
            return is_startup_approved_enabled(&val.bytes);
        }
    }
    true
}

/// 启用 / 停用开机自启。返回错误消息（含注册表 IO 失败）。
pub(crate) fn set_autostart_enabled(enable: bool) -> Result<(), String> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if enable {
        let run_key = hkcu
            .open_subkey_with_flags(RUN_KEY_PATH, KEY_SET_VALUE | KEY_QUERY_VALUE)
            .or_else(|_| hkcu.create_subkey(RUN_KEY_PATH).map(|(k, _)| k))
            .map_err(|e| format!("打开注册表 Run 键失败: {e}"))?;
        let cmd = autostart_command().ok_or("无法获取当前可执行文件路径")?;
        run_key
            .set_value(RUN_VALUE_NAME, &cmd)
            .map_err(|e| format!("写入自启注册表值失败: {e}"))?;

        // 同步将 StartupApproved\Run 标为启用（0x02），避免任务管理器之前禁用过导致不生效。
        if let Ok(approved_key) = hkcu
            .open_subkey_with_flags(
                STARTUP_APPROVED_RUN_KEY_PATH,
                KEY_SET_VALUE | KEY_QUERY_VALUE,
            )
            .or_else(|_| {
                hkcu.create_subkey(STARTUP_APPROVED_RUN_KEY_PATH)
                    .map(|(k, _)| k)
            })
        {
            let enabled_bytes = [0x02u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            let reg_val = RegValue {
                vtype: REG_BINARY,
                bytes: enabled_bytes.to_vec(),
            };
            let _ = approved_key.set_raw_value(RUN_VALUE_NAME, &reg_val);
        }
    } else {
        match hkcu.open_subkey_with_flags(RUN_KEY_PATH, KEY_SET_VALUE | KEY_QUERY_VALUE) {
            Ok(run_key) => match run_key.delete_value(RUN_VALUE_NAME) {
                Ok(()) => {}
                Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("删除自启注册表值失败: {e}")),
            },
            Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("打开注册表 Run 键失败: {e}")),
        }
        if let Ok(approved_key) = hkcu.open_subkey_with_flags(
            STARTUP_APPROVED_RUN_KEY_PATH,
            KEY_SET_VALUE | KEY_QUERY_VALUE,
        ) {
            let _ = approved_key.delete_value(RUN_VALUE_NAME);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_key_path_and_command_shape() {
        // 注册表键路径与值名（不真实写入 HKCU）。
        assert_eq!(
            RUN_KEY_PATH,
            r"Software\Microsoft\Windows\CurrentVersion\Run"
        );
        assert_eq!(RUN_VALUE_NAME, "KiteMail");
        // 命令行是带引号的可执行文件绝对路径。
        if let Some(cmd) = autostart_command() {
            assert!(cmd.starts_with('"'), "{cmd}");
            assert!(cmd.ends_with(".exe\""), "{cmd}");
        }
        // 只读查询不写注册表，能安全调用。
        let _ = is_autostart_enabled();
    }

    #[test]
    fn startup_approved_first_byte_interpretation() {
        assert!(is_startup_approved_enabled(&[0x02, 0, 0, 0]));
        assert!(is_startup_approved_enabled(&[0x06, 0, 0, 0]));
        assert!(!is_startup_approved_enabled(&[0x03, 0, 0, 0]));
        assert!(!is_startup_approved_enabled(&[0x07, 0, 0, 0]));
        assert!(is_startup_approved_enabled(&[]));
    }

    #[test]
    fn command_matches_exe_checks_exact_executable_path() {
        let exe = PathBuf::from(r"C:\Program Files\KiteMail\kitemail.exe");
        assert!(command_matches_exe(
            r#""C:\Program Files\KiteMail\kitemail.exe""#,
            &exe
        ));
        assert!(command_matches_exe(
            r#""c:/program files/kitemail/KiteMail.exe" --silent"#,
            &exe
        ));
        assert!(!command_matches_exe(r#""D:\OldBuild\kitemail.exe""#, &exe));
        assert!(!command_matches_exe("", &exe));
    }
}
