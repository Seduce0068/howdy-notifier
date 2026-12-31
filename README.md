# howdy-notifier

Linux の inotify でカメラデバイスへのアクセス（open）を検知して通知音を鳴らす Rust ツール。Howdy の認証結果そのものは取得しない。

## 設定

すべての環境変数は任意です。未設定時の既定値は次のとおりです。

| 変数 | 既定値 | 備考 |
| --- | --- | --- |
| `HOWDY_CAMERA_DEVICE` | `/dev/video2` | 監視対象のカメラデバイス（絶対パス必須） |
| `HOWDY_NOTIFY_SOUND` | `/usr/share/sounds/alsa/Front_Center.wav` | 再生する音声ファイル（絶対パス必須） |
| `HOWDY_SUDO_USER` | （未設定） | 未設定の場合は音声通知をスキップする（UID 1000 未満・`nobody` を含むシステムアカウントは指定不可） |

```bash
export HOWDY_CAMERA_DEVICE=/dev/video2
export HOWDY_NOTIFY_SOUND=/usr/share/sounds/alsa/Front_Center.wav
export HOWDY_SUDO_USER=notification-user
```

### 前提条件

- 通知音は `/usr/bin/sudo -n -u <HOWDY_SUDO_USER> -- /usr/bin/paplay -- <音声ファイル>` で非対話実行します。対象ユーザーとしてパスワードなしで paplay を実行できる sudoers 設定が必要です（例: `<実行ユーザー> ALL=(notification-user) NOPASSWD: /usr/bin/paplay`）。
- 対象ユーザーは PulseAudio セッションへ接続できる必要があります。
- カメラデバイスへの読み取り権限が必要です（root 実行または `video` グループ等）。
- 常駐実行する場合は systemd ユーザーサービス等で起動してください（デバイス不存在時は自動で再試行します）。

## ライセンス

`AGPL-3.0-or-later`（[LICENSE](LICENSE) を参照）
