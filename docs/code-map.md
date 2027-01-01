# コードマップ

変更する場所を探すための索引。フォルダごとの役割は[開発](development.md#フォルダの構成)、各ファイルの詳しい役割は、ソースの先頭の`//!`コメントにある。動作は[仕様書](specs/README.md)、しくみと理由は[設計書](design/README.md)にある。

「§」は、Soraoto DSLの仕様の節である。§71は[音源サーバーの仕様](https://github.com/puchinya/soraoto_dsl/blob/main/docs/specs/soraotoDSL/spec/12-sound-server.md)。

## 全体の流れ

```mermaid
flowchart LR
    Web["Web Player<br/>（このコンピューター）"] -->|WebSocket| Line["server: line.rs"]
    Device["Web Player<br/>（他のデバイス）"] -->|WebRTC| Rtc["server: link.rs / rtc.rs"]
    Rtc --> Line
    Tray["tray: service.rs"] -->|起動と停止| Server["server: lib.rs"]
    Server --> Line
    Line --> Program["server: program.rs"]
    Program -->|標準入出力| Inst["音源のプロセス<br/>voicevox / au / vst3 / tone"]
```

音源のプロセスは、`crates/plugin`を使って標準入出力でサーバーと話す。メッセージの形は`crates/protocol`にある。

## 目的から探す

### 通信

| 変更すること | 場所 |
|---|---|
| メッセージの種類と形（§71） | `crates/protocol/src/lib.rs` |
| CBOR（§61.1） | `crates/protocol/src/cbor.rs` |
| 分割と圧縮（§71.3） | `crates/protocol/src/flow.rs`、`pack.rs` |
| 音の形（§71.5） | `crates/protocol/src/sound.rs`、`window.rs` |
| 接続ごとのメッセージの処理 | `crates/server/src/line.rs` |
| 他のデバイスの接続、仲介サーバー、鍵（§71.9） | `crates/server/src/link.rs`、`rtc.rs`、`seal.rs`、`devices.rs` |
| 通信量の記録 | `crates/server/src/traffic.rs` |

### サーバー

| 変更すること | 場所 |
|---|---|
| 起動と全体の管理、起動の引数、受け付け | `crates/server/src/lib.rs` |
| `config.yaml`と、許可したサイト | `crates/server/src/config.rs` |
| 要求の頭の読み取り、許可を待つサイト | `crates/server/src/door.rs` |
| 音源の一覧、正規ID、スキャンのキャッシュ | `crates/server/src/catalog.rs` |
| 音源のプロセスの起動と終了 | `crates/server/src/program.rs` |
| ダウンロード、利用者のファイル、同意した規約 | `crates/server/src/download.rs`、`shelf.rs` |
| 音声メモリ（§71.7） | `crates/server/src/sounds.rs` |
| 音の圧縮、演奏中の音 | `crates/server/src/opus.rs`、`live.rs` |
| スリープの防止 | `crates/server/src/awake.rs` |

### トレイ

| 変更すること | 場所 |
|---|---|
| トレイのポップアップ、メニュー、設定、ライセンスの表示 | `crates/tray/src/main.rs` |
| 他のデバイスのウィンドウ（QRコード、中継、記録） | `crates/tray/src/phone.rs` |
| サーバーとUIのスレッドの橋渡し | `crates/tray/src/service.rs` |
| 画面の文言とヘルプ（日本語、英語） | `crates/tray/strings/` |
| 言語の選択と`msg!` | `crates/tray/src/lang.rs` |
| ログイン時の起動、フォルダを開く、クリップボード | `crates/tray/src/system.rs` |

### 音源

| 変更すること | 場所 |
|---|---|
| 音源のプログラムに共通の処理 | `crates/plugin/src/lib.rs`、`block.rs` |
| 音源のウィンドウの音（§71.8） | `crates/plugin/src/window.rs` |
| VOICEVOXの楽譜への変換 | `crates/voicevox/src/score.rs` |
| VOICEVOXのエンジンと声 | `crates/voicevox/src/voice.rs` |
| VOICEVOXのパラメータ、画面、説明 | `crates/voicevox/descriptor.json`、`archive/` |
| AU / VST3に共通のレンダリングと音の変換 | `crates/plugin-host-common/src/timeline.rs`、`audio.rs` |
| AU / VST3に共通の状態とプリセット | `crates/plugin-host-common/src/state.rs`、`presets.rs` |
| AU / VST3に共通の音符の送り方（MPE、Note Expression） | `crates/plugin-host-common/src/notes.rs` |
| AU / VST3の複数の出力の名前と、音の分け方 | `crates/plugin-host-common/src/outputs.rs` |
| AU / VST3に伝えるテンポ、拍子、位置 | `crates/plugin-host-common/src/tempo.rs` |
| AU / VST3の自動生成UI（`.soraotoui`、§69）と記述子 | `crates/plugin-host-common/src/ui.rs`、`descriptor.rs` |
| AUのスキャンとレンダリング、ウィンドウ、OSのAPI | `crates/au/src/au.rs`、`editor.rs`、`ffi.rs` |
| VST3のスキャン、読み込み、レンダリング、ウィンドウ、COM | `crates/vst3/src/scanner.rs`、`module.rs`、`vst.rs`、`editor.rs`、`com.rs` |
| 試験用の音源 | `crates/tone/src/main.rs` |

### 配布物

| 変更すること | 場所 |
|---|---|
| macOSのアプリと`.dmg` | `scripts/bundle-macos.sh`、`create-dmg-macos.sh`、`packaging/macos/` |
| Windowsのフォルダとインストーラー | `scripts/bundle-windows.ps1`、`create-installer-windows.ps1`、`packaging/windows/` |
| ライセンスの一覧 | `scripts/licenses.py` |
| バージョン | `Cargo.toml`の`[workspace.package]` |

## 試験を探す

| 試験 | 場所 |
|---|---|
| 部品ごとの試験 | 各ソースの中の`#[test]` |
| WebSocketで接続した、サーバー全体の試験 | `crates/server/tests/server.rs` |
| WebRTCで接続した、他のデバイスの試験 | `crates/server/tests/link.rs` |

画面のない試験用のサーバーは`crates/server/src/bin/test-server.rs`にある。

サーバー全体の試験は、試験用の音源`tone`を起動する。`cargo test -p server`だけを動かすときは、先に`cargo build --workspace`をする。
