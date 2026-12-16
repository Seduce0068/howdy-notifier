// SPDX-License-Identifier: AGPL-3.0-or-later
use notify::event::AccessKind;
use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher};
use std::env;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

/// 監視対象と通知音の再生ユーザーは環境変数で指定する。
///   HOWDY_CAMERA_DEVICE : 実体を直接監視するカメラデバイス
///   HOWDY_NOTIFY_SOUND  : 再生する音声ファイル
///   HOWDY_SUDO_USER     : paplay を実行するユーザー (未設定なら音声通知をスキップ)
///
/// sudo / paplay は PATH 経由で解決せず絶対パスで指定する（特権プロセスが
/// 継承した PATH に書き込み可能なディレクトリが入っていても、任意バイナリを
/// 実行させないため）。
const SUDO_BIN: &str = "/usr/bin/sudo";
const PAPLAY_BIN: &str = "/usr/bin/paplay";
/// 同時再生は1件まで。再生開始から次の再生まで最低でもこの間隔を空ける。
const PLAY_COOLDOWN: Duration = Duration::from_secs(3);
const PLAY_TIMEOUT: Duration = Duration::from_secs(10);

static PLAYING: AtomicBool = AtomicBool::new(false);
static LAST_PLAY: Mutex<Option<Instant>> = Mutex::new(None);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let device_path = env_or_default("HOWDY_CAMERA_DEVICE", "/dev/video2")?;
    let sound_path = env_or_default(
        "HOWDY_NOTIFY_SOUND",
        "/usr/share/sounds/alsa/Front_Center.wav",
    )?;
    let sudo_user = env_or_default("HOWDY_SUDO_USER", "")?;

    if !Path::new(&device_path).is_absolute() {
        return Err(format!("HOWDY_CAMERA_DEVICE must be an absolute path: {device_path}").into());
    }
    if !Path::new(&sound_path).is_absolute() {
        return Err(format!("HOWDY_NOTIFY_SOUND must be an absolute path: {sound_path}").into());
    }
    if !sudo_user.is_empty() && !is_valid_username(&sudo_user) {
        return Err(
            format!("HOWDY_SUDO_USER is not a valid non-root username: {sudo_user}").into(),
        );
    }

    println!("Monitoring: {device_path}");

    // デバイス不存在時などは終了せず、再試行して再接続に追随する。
    loop {
        if let Err(err) = watch_loop(&device_path, &sound_path, &sudo_user) {
            eprintln!("監視を開始できませんでした ({err})。5秒後に再試行します。");
            thread::sleep(Duration::from_secs(5));
        }
    }
}

/// 未設定と非Unicode値を区別する（後者は設定ミスとして明示エラーにする）。
fn env_or_default(key: &str, default: &str) -> Result<String, Box<dyn std::error::Error>> {
    match env::var_os(key) {
        None => Ok(default.to_string()),
        Some(value) => value
            .into_string()
            .map_err(|_| format!("{key} is not valid Unicode").into()),
    }
}

const SYSTEM_USERS: &[&str] = &[
    "nobody",
    "daemon",
    "bin",
    "sys",
    "sync",
    "games",
    "man",
    "lp",
    "mail",
    "news",
    "uucp",
    "proxy",
    "www-data",
    "backup",
    "list",
    "irc",
    "_apt",
    "messagebus",
    "sshd",
    "polkitd",
    "uuidd",
];

/// root とシステムアカウントを弾く。POSIX ユーザー名の慣用形のみ許可する。
fn is_valid_username(name: &str) -> bool {
    if name == "root"
        || SYSTEM_USERS.contains(&name)
        || name.starts_with("systemd-")
        || name.is_empty()
        || name.len() > 32
    {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn watch_loop(
    device_path: &str,
    sound_path: &str,
    sudo_user: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let device = PathBuf::from(device_path);
    let sound = PathBuf::from(sound_path);
    let device_for_watch = device.clone();
    let sound_for_event = sound.clone();
    let user_for_event = sudo_user.to_string();

    let watch_error: std::sync::Arc<std::sync::Mutex<Option<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let watch_error_cb = std::sync::Arc::clone(&watch_error);

    let mut watcher = RecommendedWatcher::new(
        move |res: notify::Result<notify::Event>| match res {
            Ok(event) => {
                // カメラデバイスは open されるとアクセスされる。Open のみを
                // 通知条件とし、対象パス一致も確認する（Read / Close / Metadata
                // や無関係パスでの多発を避ける）。
                if !matches!(event.kind, notify::EventKind::Access(AccessKind::Open(_))) {
                    return;
                }
                if !event.paths.iter().any(|p| p == &device_for_watch) {
                    return;
                }
                println!("Camera accessed!");
                if user_for_event.is_empty() {
                    eprintln!("HOWDY_SUDO_USER is not set; skipping sound notification");
                    return;
                }
                play_notification(&sound_for_event, &user_for_event);
            }
            Err(err) => {
                eprintln!("監視エラー: {err}");
                if let Ok(mut slot) = watch_error_cb.lock() {
                    *slot = Some(format!("watch backend error: {err}"));
                }
            }
        },
        Config::default(),
    )?;

    watcher.watch(&device, RecursiveMode::NonRecursive)?;

    loop {
        thread::sleep(Duration::from_secs(1));
        if let Ok(Some(message)) = watch_error.lock().map(|slot| slot.clone()) {
            return Err(message.into());
        }
    }
}

fn build_player(sound_path: &Path, user: &str) -> Command {
    let mut command = Command::new(SUDO_BIN);
    // -n: 認証プロンプトで停止せず、キャッシュが無ければ即失敗させる。
    command
        .arg("-n")
        .arg("-u")
        .arg(user)
        .arg(PAPLAY_BIN)
        .arg(sound_path)
        .stdin(Stdio::null());
    command
}

/// 通知音を再生し、子プロセスを必ず回収する。同時再生と連続再生を抑制する。
fn play_notification(sound_path: &Path, user: &str) {
    if PLAYING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        eprintln!("通知音の再生中のため、新規再生をスキップします");
        return;
    }
    {
        let last = LAST_PLAY.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(started) = *last {
            if started.elapsed() < PLAY_COOLDOWN {
                PLAYING.store(false, Ordering::SeqCst);
                eprintln!("通知音の冷却期間中のため、新規再生をスキップします");
                return;
            }
        }
    }
    match build_player(sound_path, user).spawn() {
        Ok(child) => {
            // Record the cooldown start only after a successful spawn, so a
            // failed launch does not suppress the next valid notification.
            let mut last = LAST_PLAY.lock().unwrap_or_else(|e| e.into_inner());
            *last = Some(Instant::now());
            drop(last);
            reap_in_background(child);
        }
        Err(err) => {
            PLAYING.store(false, Ordering::SeqCst);
            eprintln!(
                "通知音を再生できませんでした ({}): {err}",
                sound_path.display()
            );
        }
    }
}

/// 監視スレッドを塞がないよう、待機と回収は別スレッドで行う。
/// 期限を超えた子プロセスは kill して必ず回収する。
fn reap_in_background(mut child: Child) {
    thread::spawn(move || {
        let deadline = Instant::now() + PLAY_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        eprintln!("通知音プロセスが異常終了しました: {status}");
                    }
                    break;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        eprintln!("通知音プロセスがタイムアウトしたため終了させます");
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(err) => {
                    eprintln!("通知音プロセスの待機に失敗しました: {err}");
                    break;
                }
            }
        }
        PLAYING.store(false, Ordering::SeqCst);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_player_uses_sudo_with_target_user() {
        let command = build_player(Path::new("/tmp/sound.wav"), "alice");
        assert_eq!(command.get_program(), SUDO_BIN);
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec!["-n", "-u", "alice", PAPLAY_BIN, "/tmp/sound.wav"]
        );
    }

    #[test]
    fn username_validation_rejects_root_and_bad_forms() {
        assert!(is_valid_username("alice"));
        assert!(is_valid_username("_svc-1"));
        assert!(!is_valid_username("root"));
        assert!(!is_valid_username("nobody"));
        assert!(!is_valid_username("daemon"));
        assert!(!is_valid_username("systemd-resolved"));
        assert!(!is_valid_username(""));
        assert!(!is_valid_username("Alice"));
        assert!(!is_valid_username("-root"));
        assert!(!is_valid_username("a/b"));
    }
}
