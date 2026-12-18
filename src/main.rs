// SPDX-License-Identifier: AGPL-3.0-or-later
#![forbid(unsafe_code)]

use notify::event::{AccessKind, ModifyKind, RenameMode};
use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher};
use std::env;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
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

/// PLAYING フラグを確実に解放する RAII ガード。
struct PlayingGuard;

impl PlayingGuard {
    fn try_acquire() -> Option<Self> {
        PLAYING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for PlayingGuard {
    fn drop(&mut self) {
        PLAYING.store(false, Ordering::SeqCst);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let device_path = env_or_default("HOWDY_CAMERA_DEVICE", "/dev/video2")?;
    let sound_path = env_or_default(
        "HOWDY_NOTIFY_SOUND",
        "/usr/share/sounds/alsa/Front_Center.wav",
    )?;
    let sudo_user = env_or_default("HOWDY_SUDO_USER", "")?;

    validate_absolute_clean_path("HOWDY_CAMERA_DEVICE", &device_path)?;
    validate_absolute_clean_path("HOWDY_NOTIFY_SOUND", &sound_path)?;
    if !sudo_user.is_empty() && !is_valid_username(&sudo_user) {
        return Err(
            format!("HOWDY_SUDO_USER is not a valid non-root username: {sudo_user}").into(),
        );
    }

    println!("Monitoring: {device_path}");
    if sudo_user.is_empty() {
        eprintln!(
            "HOWDY_SUDO_USER is not set; camera access will be logged without sound notification"
        );
    }

    // デバイス不存在時などは終了せず、再試行して再接続に追随する。
    loop {
        if let Err(err) = watch_loop(&device_path, &sound_path, &sudo_user) {
            eprintln!("監視を開始できませんでした ({err})。5秒後に再試行します。");
            thread::sleep(Duration::from_secs(5));
        }
    }
}

/// 絶対パスかつファイル名を持ち、親ディレクトリ参照 (`..`) や制御文字を含まないことを検証する。
fn validate_absolute_clean_path(name: &str, raw: &str) -> Result<(), Box<dyn std::error::Error>> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(format!("{name} must be a non-empty path without control characters").into());
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(format!("{name} must be an absolute path: {raw}").into());
    }
    if path.file_name().is_none() {
        return Err(format!("{name} must refer to a file or device path, not root: {raw}").into());
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("{name} must not contain parent traversal ('..'): {raw}").into());
    }
    Ok(())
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

#[derive(Debug, PartialEq, Eq)]
enum WatchAction {
    Ignore,
    Notify,
    Reconnect,
}

fn classify_event(event: &notify::Event, watched_device: &Path) -> WatchAction {
    if !event.paths.iter().any(|p| p == watched_device) {
        return WatchAction::Ignore;
    }
    match event.kind {
        notify::EventKind::Access(AccessKind::Open(_)) => WatchAction::Notify,
        // USB カメラの抜去やリネームでデバイスノードが失われた場合、inotify ウォッチが
        // 失効したまま無期限に待機しないよう再接続ループへ戻す。
        notify::EventKind::Remove(_)
        | notify::EventKind::Modify(ModifyKind::Name(RenameMode::From | RenameMode::Both)) => {
            WatchAction::Reconnect
        }
        _ => WatchAction::Ignore,
    }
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

    let (error_tx, error_rx) = mpsc::channel::<String>();

    let mut watcher = RecommendedWatcher::new(
        move |res: notify::Result<notify::Event>| match res {
            Ok(event) => match classify_event(&event, &device_for_watch) {
                WatchAction::Ignore => {}
                WatchAction::Reconnect => {
                    eprintln!("監視対象デバイスが削除または移動されました; 再監視を予約します");
                    let _ = error_tx.send("watched device removed or renamed".to_string());
                }
                WatchAction::Notify => {
                    println!("Camera accessed!");
                    if user_for_event.is_empty() {
                        eprintln!("HOWDY_SUDO_USER is not set; skipping sound notification");
                        return;
                    }
                    play_notification(&sound_for_event, &user_for_event);
                }
            },
            Err(err) => {
                eprintln!("監視エラー: {err}");
                let _ = error_tx.send(format!("watch backend error: {err}"));
            }
        },
        Config::default(),
    )?;

    watcher.watch(&device, RecursiveMode::NonRecursive)?;

    // ポーリングせずチャネルで待機し、デバイス抜去・監視エラー時に即座に再接続へ戻る。
    match error_rx.recv() {
        Ok(message) => Err(message.into()),
        Err(_) => Err("watch callback channel disconnected".into()),
    }
}

fn build_player(sound_path: &Path, user: &str) -> Command {
    let mut command = Command::new(SUDO_BIN);
    // -n: 認証プロンプトで停止せず、キャッシュが無ければ即失敗させる。
    // `--` で sudo および paplay 双方のオプション終端を明示する。
    command
        .arg("-n")
        .arg("-u")
        .arg(user)
        .arg("--")
        .arg(PAPLAY_BIN)
        .arg("--")
        .arg(sound_path)
        .stdin(Stdio::null());
    command
}

/// 通知音を再生し、子プロセスを必ず回収する。同時再生と連続再生を抑制する。
fn play_notification(sound_path: &Path, user: &str) {
    let Some(guard) = PlayingGuard::try_acquire() else {
        eprintln!("通知音の再生中のため、新規再生をスキップします");
        return;
    };
    {
        let last = LAST_PLAY.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(started) = *last {
            if started.elapsed() < PLAY_COOLDOWN {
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
            reap_in_background(child, guard);
        }
        Err(err) => {
            eprintln!(
                "通知音を再生できませんでした ({}): {err}",
                sound_path.display()
            );
        }
    }
}

/// スロットに残っている子プロセスを確実に終了・回収する。
fn kill_and_reap_slot(child_slot: &Mutex<Option<Child>>) -> bool {
    let mut slot = child_slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(mut child) = slot.take() {
        let _ = child.kill();
        let _ = child.wait();
        true
    } else {
        false
    }
}

/// 監視スレッドを塞がないよう、待機と回収は別スレッドで行う。
/// 期限を超えた子プロセスは kill して必ず回収する。
fn reap_in_background(child: Child, guard: PlayingGuard) {
    let child_slot = Arc::new(Mutex::new(Some(child)));
    let child_for_thread = Arc::clone(&child_slot);
    let spawned = thread::Builder::new()
        .name("howdy-reaper".to_string())
        .spawn(move || {
            let _guard = guard;
            let Some(mut child) = child_for_thread
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            else {
                return;
            };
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
        });
    if let Err(err) = spawned {
        eprintln!("回収スレッドを起動できませんでした ({err}); 子プロセスを終了します");
        // spawn に失敗した場合、クロージャは実行されずに drop されるため guard は
        // 解放済み。共有スロットから子プロセスを取り出して確実に終了・回収する。
        kill_and_reap_slot(&child_slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessMode, ModifyKind, RemoveKind, RenameMode};
    use notify::{Event, EventKind};

    #[test]
    fn build_player_uses_sudo_with_target_user_and_option_terminators() {
        let command = build_player(Path::new("/tmp/sound.wav"), "alice");
        assert_eq!(command.get_program(), SUDO_BIN);
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "-n",
                "-u",
                "alice",
                "--",
                PAPLAY_BIN,
                "--",
                "/tmp/sound.wav"
            ]
        );
    }

    #[test]
    fn validate_absolute_clean_path_rejects_relative_and_traversal() {
        assert!(validate_absolute_clean_path("P", "/dev/video2").is_ok());
        assert!(validate_absolute_clean_path("P", "").is_err());
        assert!(validate_absolute_clean_path("P", "dev/video2").is_err());
        assert!(validate_absolute_clean_path("P", "/dev/../etc/passwd").is_err());
        assert!(validate_absolute_clean_path("P", "/dev/video\0").is_err());
    }

    #[test]
    fn classify_event_triggers_reconnect_on_device_removal_or_rename() {
        let watched = Path::new("/dev/video2");
        let remove_event =
            Event::new(EventKind::Remove(RemoveKind::File)).add_path(watched.to_path_buf());
        assert_eq!(
            classify_event(&remove_event, watched),
            WatchAction::Reconnect
        );

        let rename_from_event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .add_path(watched.to_path_buf());
        assert_eq!(
            classify_event(&rename_from_event, watched),
            WatchAction::Reconnect
        );

        let rename_both_event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(watched.to_path_buf());
        assert_eq!(
            classify_event(&rename_both_event, watched),
            WatchAction::Reconnect
        );

        let open_event = Event::new(EventKind::Access(AccessKind::Open(AccessMode::Any)))
            .add_path(watched.to_path_buf());
        assert_eq!(classify_event(&open_event, watched), WatchAction::Notify);

        let other_path =
            Event::new(EventKind::Remove(RemoveKind::File)).add_path(PathBuf::from("/dev/video0"));
        assert_eq!(classify_event(&other_path, watched), WatchAction::Ignore);
    }

    #[test]
    fn kill_and_reap_slot_terminates_and_reaps_child() {
        let child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let slot = Mutex::new(Some(child));
        assert!(kill_and_reap_slot(&slot));
        assert!(!kill_and_reap_slot(&slot));
    }

    #[test]
    fn playing_guard_releases_flag_on_drop() {
        PLAYING.store(false, Ordering::SeqCst);
        {
            let guard = PlayingGuard::try_acquire();
            assert!(guard.is_some());
            assert!(PlayingGuard::try_acquire().is_none());
        }
        assert!(!PLAYING.load(Ordering::SeqCst));
        assert!(PlayingGuard::try_acquire().is_some());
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

    #[test]
    fn validate_absolute_clean_path_rejects_control_chars_and_root() {
        assert!(validate_absolute_clean_path("P", "/").is_err());
        assert!(validate_absolute_clean_path("P", "///").is_err());
        assert!(validate_absolute_clean_path("P", "/dev/video2\nforged").is_err());
        assert!(validate_absolute_clean_path("P", "/dev/video2\r").is_err());
        assert!(validate_absolute_clean_path("P", "/dev/video2\x1b[31m").is_err());
    }

    #[test]
    fn username_validation_enforces_length_bounds() {
        let len_32 = "a".repeat(32);
        let len_33 = "a".repeat(33);
        assert!(is_valid_username(&len_32));
        assert!(!is_valid_username(&len_33));
    }
}
