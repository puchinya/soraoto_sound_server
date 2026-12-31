# 設定

よく使う設定は、トレイの「設定」タブで変えられる。「設定」タブにないものは、SoraotoSoundServerを終了して`config.yaml`を書き換え、起動し直す。

## config.yaml

| キー | 初めの値 | 意味 |
|---|---|---|
| `port` | `47810` | 待ち受けるポート |
| `language` | `auto` | 画面の言語。`auto`はコンピューターの言語に合わせる。`ja`は日本語、`en`は英語 |
| `websocket` | `true` | このコンピューターのブラウザーからの接続（WebSocket）を使用する |
| `webrtc` | `false` | 他のデバイスからの接続（WebRTC）を使用する |
| `keep_awake` | `false` | 起動中はスリープを防止する |
| `vst3` | `false` | VST3の音源を使用する |
| `au` | `false` | Audio Unitの音源を使用する（macOSだけ） |
| `devices` | `2` | 他のデバイスの同時接続数（1〜5） |
| `sound_memory_mb` | `500` | デバイスごとの音声メモリ（MB、200以上） |
| `record_days` | `90` | 通信量の記録を残す日数 |
| `development` | `false` | [開発モード](development.md#開発モード)を使う |
| `broker` | `wss://link.soraoto.app` | 他のデバイスとの接続に使う仲介サーバー |
| `site` | `https://soraoto.app/` | 登録のQRコードで開くWeb Player |

許可したサイトも、このファイルに保存する。

知らないキーや、形の違う値があると起動しない。`devices`と`sound_memory_mb`が範囲の外なら、最も近い値を使う。書いたコメントは残らない。

## 保存する場所

設定とデータは、`~/.soraoto_sound_server`に保存する。

| 場所 | 中身 |
|---|---|
| `config.yaml` | 設定と、許可したサイト |
| `devices.json` | 登録したデバイスと、その鍵。ほかの人に渡さない |
| `connections.jsonl` | 他のデバイスの接続ごとの、経路別の通信量の記録 |
| `resources/plugin-scan-cache.json` | VST3 / Audio Unitのスキャン結果 |
| `resources/plugins` | 音源ごとの声、部品、プリセット、同意した規約、音源の状態 |

許可の解除と、設定やデータのフォルダを開く操作は、トレイで行う。Web Playerからは、これらの場所や許可の一覧を見られない。

## 音声メモリ

作った音はメモリだけに置き、ディスクには書かない。圧縮して、デバイスごとに分けて持つ。このコンピューターのブラウザーは、合わせて1台と数える。

- 1台が使う量は、「設定」タブの「デバイスごとの音声メモリ」か`sound_memory_mb`で、1 MB単位で選べる。超えると、長く使っていない音から消す。
- 接続が切れても、10分は残す。サーバーを終了すると、すべて消える。
