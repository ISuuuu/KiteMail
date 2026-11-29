//! 提示音：随包内置音源、音色解析与 Windows 异步播放入口。
//!
//! 音源用 `include_bytes!` 编译进二进制（44.1kHz / 单声道 / 16bit WAV），
//! 不依赖运行时文件，安装包与便携版行为一致。播放走 `PlaySoundW` 的
//! `SND_ASYNC | SND_MEMORY | SND_NODEFAULT`：
//!
//! - `SND_ASYNC`：立即返回，不阻塞 GPUI 主线程；
//! - `SND_MEMORY`：直接播放二进制里的 WAV 镜像；
//! - `SND_NODEFAULT`：没有音频设备或数据无法解码时静默返回，绝不回退系统
//!   默认提示音，避免绕过「新邮件提示音」开关。
//!
//! 设置页试听、新信通知与发信确认共用 [`play`]，音色只决定音源。

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// 内置音色 ID（顺序与 `mail-core` 的 `BUILTIN_SOUNDS` 一致）。
pub(crate) const SOUND_IDS: [&str; 4] = ["click", "hum", "string", "swing"];

/// 默认音色：未知 / 空值回退到它，保证配置损坏时仍有声音可播。
pub(crate) const DEFAULT_SOUND: &str = SOUND_IDS[0];

/// 发信确认音使用的内置音色（随包音源里最柔和的一档）。
pub(crate) const SEND_SOUND: &str = "string";

const CLICK_WAV: &[u8] = include_bytes!("../resources/sounds/click.wav");
const HUM_WAV: &[u8] = include_bytes!("../resources/sounds/hum.wav");
const STRING_WAV: &[u8] = include_bytes!("../resources/sounds/string.wav");
const SWING_WAV: &[u8] = include_bytes!("../resources/sounds/swing.wav");

/// 把偏好里的音色 ID 规范成内置音色；未知或空值回退 [`DEFAULT_SOUND`]。
pub(crate) fn resolve_sound(id: &str) -> &'static str {
    match id.trim().to_ascii_lowercase().as_str() {
        "hum" => "hum",
        "string" => "string",
        "swing" => "swing",
        "click" => "click",
        _ => DEFAULT_SOUND,
    }
}

/// 音色 ID 对应的随包 WAV 字节；未知 ID 回退默认音色。
pub(crate) fn sound_bytes(id: &str) -> &'static [u8] {
    match resolve_sound(id) {
        "hum" => HUM_WAV,
        "string" => STRING_WAV,
        "swing" => SWING_WAV,
        _ => CLICK_WAV,
    }
}

/// 统一播放入口：解析音色后异步播放。任何失败（无音频设备、数据异常）都
/// 静默返回，不 panic、不阻塞调用线程。
pub(crate) fn play(id: &str) {
    platform::play(sound_bytes(id));
}

/// 设置页「试听」：与通知共用同一入口，可重复点击（每次重新播放）。
pub(crate) fn preview(id: &str) {
    play(id);
}

/// 一条新信通知的提示音方案。
///
/// 拆成「应用是否发声」与「气泡是否静音」两件事：声音一律由本模块按随包音源
/// 播放，托盘气泡始终要求系统静音，系统默认提示音无法绕过开关。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NewMailSoundPlan {
    /// 应用是否播放随包提示音。
    pub(crate) play: bool,
    /// 托盘气泡是否要求系统静音（恒为真）。
    pub(crate) balloon_silent: bool,
}

/// 按「新邮件提示音」开关给出提示音方案；开关变更后下一次事件立即生效。
pub(crate) fn new_mail_plan(enabled: bool) -> NewMailSoundPlan {
    NewMailSoundPlan {
        play: enabled,
        balloon_silent: true,
    }
}

/// 新信提示音同一波通知只响一次的时间窗。多个账号先后同步完成、或一次同
/// 步里多封新邮件合并成一条通知时，都落在同一波里。
const NEW_MAIL_WINDOW: Duration = Duration::from_millis(1200);

/// 新信提示音闸门：一批通知只放行一次播放请求。
///
/// 时间戳由调用方传入（毫秒），便于单测直接构造时序而不真播声音。
#[derive(Debug, Default)]
pub(crate) struct NewMailSoundGate {
    /// 上次放行播放的时刻；`None` 表示本次运行尚未播放过。
    last_played_ms: Option<u64>,
}

impl NewMailSoundGate {
    /// 判定此刻是否应播放，并在放行时记录时刻。同一波通知（多封合并、多账号
    /// 同波同步）只放行第一次。
    pub(crate) fn admit(&mut self, now_ms: u64) -> bool {
        if let Some(last) = self.last_played_ms {
            if now_ms.saturating_sub(last) < NEW_MAIL_WINDOW.as_millis() as u64 {
                return false;
            }
        }
        self.last_played_ms = Some(now_ms);
        true
    }
}

fn gate() -> &'static Mutex<NewMailSoundGate> {
    static GATE: OnceLock<Mutex<NewMailSoundGate>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(NewMailSoundGate::default()))
}

fn clock_start() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// 新信提示音（按通知批次调用一次）。返回是否真的请求了播放，供日志与
/// 单测断言使用。调用方须先按 [`new_mail_plan`] 判断开关。
pub(crate) fn play_new_mail(id: &str) -> bool {
    let now_ms = clock_start().elapsed().as_millis() as u64;
    let admitted = match gate().lock() {
        Ok(mut g) => g.admit(now_ms),
        // 锁中毒（其他线程 panic）时宁可少放一次声音，也不 panic。
        Err(_) => false,
    };
    if admitted {
        play(id);
    }
    admitted
}

/// 发信提示音：仅在 worker 确认服务端已接收后调用一次。撤销、仅落盘排队与
/// 投递失败都不会走到这里。返回是否真的请求了播放。
pub(crate) fn play_send(enabled: bool) -> bool {
    if !enabled {
        return false;
    }
    play(SEND_SOUND);
    true
}

#[cfg(windows)]
mod platform {
    /// `PlaySoundW` 标志（`mmsystem.h`）。
    const SND_ASYNC: u32 = 0x0001;
    const SND_NODEFAULT: u32 = 0x0002;
    const SND_MEMORY: u32 = 0x0004;

    #[link(name = "winmm")]
    extern "system" {
        /// Windows 多媒体播放接口；`SND_MEMORY` 下 `sound` 指向内存中的 WAV 镜像。
        fn PlaySoundW(sound: *const u8, hmod: *mut core::ffi::c_void, flags: u32) -> i32;
    }

    pub(super) fn play(wav: &'static [u8]) {
        if wav.is_empty() {
            return;
        }
        // 音源是 `include_bytes!` 的静态数据，异步播放期间始终有效。
        let flags = SND_ASYNC | SND_MEMORY | SND_NODEFAULT;
        // SAFETY: `wav` 指向编译期静态字节，长度覆盖整个 WAV 镜像；标志固定为
        // 内存异步播放，`hmod` 在 `SND_MEMORY` 下被忽略，传空指针。
        unsafe {
            let _ = PlaySoundW(wav.as_ptr(), core::ptr::null_mut(), flags);
        }
    }
}

#[cfg(not(windows))]
mod platform {
    /// 非 Windows 构建（单测 / 交叉检查）没有音频后端，静默返回。
    pub(super) fn play(_wav: &'static [u8]) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_wav(bytes: &[u8]) -> bool {
        bytes.len() > 44 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE"
    }

    #[test]
    fn every_builtin_sound_ships_its_own_wav() {
        let mut seen: Vec<&'static [u8]> = Vec::new();
        for id in SOUND_IDS {
            assert_eq!(resolve_sound(id), id, "{id} 应原样解析");
            let bytes = sound_bytes(id);
            assert!(is_wav(bytes), "{id} 应随包一个合法 WAV");
            assert!(
                !seen.iter().any(|b| *b == bytes),
                "{id} 的音源不应与他人重复"
            );
            seen.push(bytes);
        }
        assert_eq!(seen.len(), SOUND_IDS.len());
    }

    #[test]
    fn bundled_wavs_are_short_mono_44k() {
        for id in SOUND_IDS {
            let bytes = sound_bytes(id);
            let u16_at = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
            let u32_at = |at: usize| {
                u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
            };
            assert_eq!(u16_at(20), 1, "{id} 应为 PCM");
            assert_eq!(u16_at(22), 1, "{id} 应为单声道");
            assert_eq!(u32_at(24), 44_100, "{id} 采样率应为 44100");
            assert_eq!(u16_at(34), 16, "{id} 应为 16bit");
            // 提示音必须短：每段不超过 1 秒，避免盖住后续通知。
            let frames = u32_at(40) / 2;
            assert!(frames <= 44_100, "{id} 时长应在 1 秒以内");
        }
    }

    #[test]
    fn unknown_sound_falls_back_to_default_and_still_plays() {
        for bad in ["", "  ", "bell", "../click.wav", "CLICKY"] {
            assert_eq!(resolve_sound(bad), DEFAULT_SOUND, "{bad:?} 应回退默认音色");
            assert!(is_wav(sound_bytes(bad)), "{bad:?} 回退后仍须可播放");
        }
        // 大小写与空白不应影响已知音色。
        assert_eq!(resolve_sound(" HUM "), "hum");
    }

    #[test]
    fn a_batch_of_new_mail_plays_once() {
        let mut gate = NewMailSoundGate::default();
        // 同一批通知（含多封合并、多账号同波同步）只放行第一次。
        assert!(gate.admit(1_000));
        assert!(!gate.admit(1_000));
        assert!(!gate.admit(2_199));
        // 时间窗之后的一批新信重新响一次。
        assert!(gate.admit(2_200));
        assert!(!gate.admit(2_400));
    }

    #[test]
    fn sound_switched_off_requests_no_playback_and_silences_the_balloon() {
        let off = new_mail_plan(false);
        assert!(!off.play, "关闭提示音时不得请求播放");
        assert!(off.balloon_silent, "关闭提示音时气泡必须静音");

        let on = new_mail_plan(true);
        assert!(on.play);
        // 声音只由应用播放，气泡恒要求系统静音，避免系统默认音重复或绕过开关。
        assert!(on.balloon_silent);

        // 发信音在关闭时同样不请求播放。
        assert!(!play_send(false));
    }
}
