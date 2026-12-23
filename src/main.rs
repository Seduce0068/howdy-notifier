// SPDX-License-Identifier: AGPL-3.0-or-later
#![forbid(unsafe_code)]

use inotify::{EventMask, Inotify, WatchMask};
use std::env;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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
    if !sudo_user.is_empty() {
        validate_sudo_user(&sudo_user)?;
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

const PASSWD_PATH: &str = "/etc/passwd";

/// UID が一般ユーザーとして扱える範囲かを判定する。システムアカウント
/// (UID < 1000) と nobody (65534) は通知音の再生ユーザーにできない。
fn is_allowed_uid(uid: u32) -> bool {
    uid >= 1000 && uid != 65534
}

/// passwd 形式の行からユーザーの UID を引く。書式が壊れた行は無視し、
/// 同じ名前の有効な行があればそれを採用する。
fn lookup_uid(passwd: &str, user: &str) -> Option<u32> {
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        fields.next()?;
        let uid = fields.next()?.parse::<u32>().ok()?;
        (name == user).then_some(uid)
    })
}

/// passwd 内容からユーザーの UID を解決し、一般ユーザーの範囲かを判定する純関数。
/// 見つからない・範囲外なら Err（呼び出し側は拒否する）。
fn resolve_allowed_uid(passwd: &str, user: &str) -> Result<u32, String> {
    let uid = lookup_uid(passwd, user).ok_or_else(|| format!("user not found: {user}"))?;
    if !is_allowed_uid(uid) {
        return Err(format!("uid {uid} is not a regular user: {user}"));
    }
    Ok(uid)
}

/// HOWDY_SUDO_USER の名前と UID を検証する。passwd を読めない場合は
/// 安全側に倒して拒否する（fail-closed）。
fn validate_sudo_user(user: &str) -> Result<(), Box<dyn std::error::Error>> {
    if !is_valid_username(user) {
        return Err(format!("HOWDY_SUDO_USER is not a valid non-root username: {user}").into());
    }
    let passwd = std::fs::read_to_string(PASSWD_PATH)
        .map_err(|err| format!("cannot read {PASSWD_PATH}: {err}"))?;
    resolve_allowed_uid(&passwd, user)
        .map_err(|err| format!("HOWDY_SUDO_USER is not allowed: {err}"))?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum WatchAction {
    Ignore,
    Notify,
    Reconnect,
}

fn classify_mask(mask: EventMask) -> WatchAction {
    if mask.contains(EventMask::OPEN) {
        WatchAction::Notify
    } else if mask.intersects(EventMask::DELETE_SELF | EventMask::MOVE_SELF | EventMask::IGNORED) {
        // USB カメラの抜去やリネームでデバイスノードが失われた場合、inotify ウォッチが
        // 失効したまま無期限に待機しないよう再接続ループへ戻す。
        WatchAction::Reconnect
    } else {
        WatchAction::Ignore
    }
}

fn watch_loop(
    device_path: &str,
    sound_path: &str,
    sudo_user: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let device = PathBuf::from(device_path);
    let sound = PathBuf::from(sound_path);

    let mut inotify = Inotify::init()?;
    inotify.add_watch(
        &device,
        WatchMask::OPEN | WatchMask::DELETE_SELF | WatchMask::MOVE_SELF,
    )?;

    let mut buffer = [0u8; 4096];
    loop {
        let events = inotify.read_events_blocking(&mut buffer)?;
        for event in events {
            match classify_mask(event.mask) {
                WatchAction::Ignore => {}
                WatchAction::Reconnect => {
                    eprintln!("監視対象デバイスが削除または移動されました; 再監視を予約します");
                    return Err("watched device removed or renamed".into());
                }
                WatchAction::Notify => {
                    println!("Camera accessed!");
                    if sudo_user.is_empty() {
                        eprintln!("HOWDY_SUDO_USER is not set; skipping sound notification");
                        continue;
                    }
                    play_notification(&sound, sudo_user);
                }
            }
        }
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
        kill_and_reap_child(&mut child);
        true
    } else {
        false
    }
}

/// 子プロセスを終了させ、ゾンビを残さないよう必ず回収する。
fn kill_and_reap_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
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
                            kill_and_reap_child(&mut child);
                            break;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(err) => {
                        eprintln!("通知音プロセスの待機に失敗しました: {err}");
                        kill_and_reap_child(&mut child);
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
    use std::fs::File;
    use std::time::{SystemTime, UNIX_EPOCH};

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
    fn classify_mask_maps_open_to_notify_and_self_events_to_reconnect() {
        assert_eq!(classify_mask(EventMask::OPEN), WatchAction::Notify);
        assert_eq!(
            classify_mask(EventMask::DELETE_SELF),
            WatchAction::Reconnect
        );
        assert_eq!(classify_mask(EventMask::MOVE_SELF), WatchAction::Reconnect);
        assert_eq!(classify_mask(EventMask::IGNORED), WatchAction::Reconnect);
        assert_eq!(classify_mask(EventMask::ACCESS), WatchAction::Ignore);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inotify_delivers_open_event_for_watched_file() {
        struct TempFile(PathBuf);

        impl Drop for TempFile {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        let temp = TempFile(env::temp_dir().join(format!(
            "howdy-notifier-open-{}-{unique}",
            std::process::id()
        )));
        File::create(&temp.0).expect("create temp file");

        let mut inotify = Inotify::init().expect("init inotify");
        inotify
            .add_watch(&temp.0, WatchMask::OPEN)
            .expect("watch temp file");

        let opened_path = temp.0.clone();
        let opener = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            File::open(&opened_path).expect("open watched file");
        });

        // 読み取りは非ブロッキングなので、イベント到着まで期限付きでポーリングする。
        let mut buffer = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_open = false;
        while Instant::now() < deadline && !saw_open {
            let events = inotify
                .read_events(&mut buffer)
                .expect("read inotify events");
            saw_open = events
                .into_iter()
                .any(|event| event.mask.contains(EventMask::OPEN));
            if !saw_open {
                thread::sleep(Duration::from_millis(10));
            }
        }
        opener.join().expect("opener thread");
        assert!(saw_open, "OPEN event was not delivered within the timeout");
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
    fn kill_and_reap_child_terminates_and_waits() {
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        kill_and_reap_child(&mut child);
        // wait 済みなら try_wait は保存された終了状態を返し、再度ブロックしない。
        let status = child.try_wait().expect("try_wait after reap");
        assert!(status.is_some(), "child must be reaped");
        assert!(!status.expect("status").success());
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

    const PASSWD_FIXTURE: &str = "\
root:x:0:0:root:/root:/bin/bash
daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin
dhcpcd:x:100:101:dhcpcd:/var/lib/dhcpcd:/usr/sbin/nologin
nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin
alice:x:1000:1000:Alice:/home/alice:/bin/bash
";

    #[test]
    fn uid_validation_rejects_root_system_and_nobody() {
        assert!(resolve_allowed_uid(PASSWD_FIXTURE, "root").is_err());
        assert!(resolve_allowed_uid(PASSWD_FIXTURE, "daemon").is_err());
        assert!(resolve_allowed_uid(PASSWD_FIXTURE, "dhcpcd").is_err());
        assert!(resolve_allowed_uid(PASSWD_FIXTURE, "nobody").is_err());
        assert_eq!(resolve_allowed_uid(PASSWD_FIXTURE, "alice"), Ok(1000));
        assert!(resolve_allowed_uid(PASSWD_FIXTURE, "charlie").is_err());
    }

    #[test]
    fn uid_validation_ignores_malformed_passwd_lines() {
        let passwd = "\
alice:x:not-a-number:1000:Alice:/home/alice:/bin/bash
broken
bob
alice:x:1000:1000:Alice:/home/alice:/bin/bash
";
        assert_eq!(resolve_allowed_uid(passwd, "alice"), Ok(1000));
        assert!(resolve_allowed_uid(passwd, "bob").is_err());
    }
}
