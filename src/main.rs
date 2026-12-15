use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher};
use std::env;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::thread;

/// 監視対象と通知音の再生ユーザーは環境変数で指定する。
///   HOWDY_CAMERA_DEVICE : 実体を直接監視するカメラデバイス
///   HOWDY_NOTIFY_SOUND  : 再生する音声ファイル
///   HOWDY_SUDO_USER     : paplay を実行するユーザー (未設定なら音声通知をスキップ)
fn env_non_empty(key: &str, default: &str) -> String {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let device_path = env_non_empty("HOWDY_CAMERA_DEVICE", "/dev/video2");
    let sound_path = PathBuf::from(env_non_empty(
        "HOWDY_NOTIFY_SOUND",
        "/usr/share/sounds/alsa/Front_Center.wav",
    ));
    let sudo_user = env::var("HOWDY_SUDO_USER")
        .ok()
        .map(|v| v.trim().to_string())
        .unwrap_or_default();

    println!("Monitoring: {device_path}");

    let mut watcher = RecommendedWatcher::new(
        move |res: notify::Result<notify::Event>| match res {
            Ok(event) => {
                // カメラデバイスは open されるとアクセスされる
                if event.kind.is_access() {
                    println!("Camera accessed!");
                    if sudo_user.is_empty() {
                        eprintln!("HOWDY_SUDO_USER is not set; skipping sound notification");
                        return;
                    }
                    play_notification(&sound_path, &sudo_user);
                }
            }
            Err(err) => eprintln!("監視エラー: {err}"),
        },
        Config::default(),
    )?;

    watcher.watch(Path::new(&device_path), RecursiveMode::NonRecursive)?;

    loop {
        thread::sleep(std::time::Duration::from_secs(1));
    }
}

fn build_player(sound_path: &Path, user: &str) -> Command {
    let mut command = Command::new("sudo");
    command
        .arg("-u")
        .arg(user)
        .arg("--")
        .arg("paplay")
        .arg("--")
        .arg(sound_path);
    command
}

/// 通知音を再生し、子プロセスを必ず回収する。
fn play_notification(sound_path: &Path, user: &str) {
    match build_player(sound_path, user).spawn() {
        Ok(child) => reap_in_background(child),
        Err(err) => eprintln!(
            "通知音を再生できませんでした ({}): {err}",
            sound_path.display()
        ),
    }
}

/// 監視スレッドを塞がないよう、待機と回収は別スレッドで行う。
fn reap_in_background(mut child: Child) {
    thread::spawn(move || match child.wait() {
        Ok(status) if status.success() => {}
        Ok(status) => eprintln!("通知音プロセスが異常終了しました: {status}"),
        Err(err) => eprintln!("通知音プロセスの待機に失敗しました: {err}"),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_player_uses_sudo_with_target_user() {
        let command = build_player(Path::new("/tmp/sound.wav"), "alice");
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec!["-u", "alice", "--", "paplay", "--", "/tmp/sound.wav"]
        );
    }

    #[test]
    fn env_non_empty_falls_back_when_unset() {
        assert_eq!(
            env_non_empty("HOWDY_NOTIFIER_UNSET_TEST_VAR_20261216", "/dev/video2"),
            "/dev/video2"
        );
    }
}
