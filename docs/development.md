# 開発

## ビルド

Rust 1.100.1以上が要る。Windowsでは、先に[WinUI 3の準備](#windows)をする。

```bash
cargo build --release
```

ビルドしたら、起動する。

```bash
./target/release/soraoto-sound-server-tray
```

### 起動の引数

開発と試験のときに使う。

| 引数 | 意味 |
|---|---|
| `--port 番号` | 待ち受けるポート。書かなければ`config.yaml`の番号で、初めは47810 |
| `--home フォルダ` | 設定とデータの場所。書かなければ`~/.soraoto_sound_server` |
| `--plugin プログラム` | 使う音源のプログラム。何度でも書ける。書かなければ、サーバーの隣にある`soraoto-voicevox` |

## フォルダの構成

| フォルダ | 内容 |
|---|---|
| `crates/protocol` | メッセージ、CBOR、圧縮、音の形 |
| `crates/server` | WebSocket、WebRTC、許可、ダウンロード、音の圧縮とメモリ、音源のプロセスの管理、試験用のサーバー（`test-server`） |
| `crates/tray` | elwinduiを使ったアプリ（`SoraotoSoundServer`） |
| `crates/plugin` | 音源のプログラムを書くための部品。ウィンドウの音もここで作る |
| `crates/plugin-host-common` | VST3 / Audio Unitに共通のオフラインレンダリング、状態の管理、`.soraotoui`の生成 |
| `crates/au` | Audio Unitのスキャンとホスト（`soraoto-au`、macOS） |
| `crates/vst3` | VST3のスキャンとホスト（`soraoto-vst3`、macOS / Windows） |
| `crates/voicevox` | VOICEVOXの音源（`soraoto-voicevox`） |
| `crates/tone` | 試験用の音源 |

音源は別のプロセスで動き、WASM Pluginと同じIFを持つ。WebSocketとWebRTCは、その呼び出しを運ぶ。

- 通信の決まり: Soraoto DSLの[仕様§71](https://github.com/puchinya/soraoto_dsl/blob/main/docs/specs/soraotoDSL/spec/12-sound-server.md)
- このサーバーの動作: [仕様書](specs/README.md)
- 内部のしくみ: [設計書](design/README.md)

## 試験

```bash
cargo test
```

Web Playerと接続した試験は、`soraoto_dsl`の`engine/host/remote.test.ts`と`web-player/tests/browser/server.spec.ts`にある。2つのリポジトリを同じフォルダに並べ、`cargo build`と`cargo build --release`をしてから動かす。歌う試験は、`local/`に公式の声と部品があるときだけ動く。

### 試験用のサーバー

`test-server`は、画面のないサーバーで、このリポジトリと`soraoto_dsl`の自動の試験が使う。配布物には入れない。VST3 / Audio Unitの音源のウィンドウは使えない。

- 標準出力の最初の行に、WebSocketのアドレスを出す。
- 標準入力の`yes`か`no`の行で、許可を待っているサイトに答える。`revoke ID`の行で、サイトかデバイスの許可を解除する。IDは`config.yaml`と`devices.json`にある。
- [起動の引数](#起動の引数)に加えて、次を使える。

| 引数 | 意味 |
|---|---|
| `--pair` | 起動したときに、デバイスを登録するQRコードのURLを標準出力に出す |
| `--code 登録コード` | 中継を使うための登録コードを登録する |

## 開発モード

トレイの「設定」タブの「開発モード」をオンにすると、他のデバイスとの接続に、開発用の仲介サーバー（`linkdev.soraoto.app`）とサイト（`dev.soraoto.app`）を使う。初めはオフで、切り替えはすぐに効く。`test-server`では、`config.yaml`に`development: true`と書いてから起動する。

- 登録コードは、開発用と本番用で別である。それぞれで登録する。
- 登録したデバイスは、登録したときのサイトから使う。もう一方のモードの間は、接続できない。
- 切り替えると、出していたQRコードは使えなくなる。使っている途中の接続は続く。

## 配布物を作る

### macOS

`soraoto-voicevox`、`soraoto-au`、`soraoto-vst3`を同梱して署名したアプリを作る。

```bash
bash scripts/bundle-macos.sh
```

続けて`.dmg`を作る。

```bash
bash scripts/create-dmg-macos.sh
```

アプリと`.dmg`を一度に作るときは、`DMG_PATH`を指定する。

```bash
DMG_PATH=target/release/SoraotoSoundServer-macos.dmg bash scripts/bundle-macos.sh
```

`SIGNING_IDENTITY="Developer ID Application: ..."`を指定すると、Hardened Runtimeを有効にして署名し、`.dmg`にもタイムスタンプ付きで署名する。指定しなければad-hoc署名になる。

### Windows

WinUI 3を使うため、初回のビルドの前に、.NET SDK 8以降でNuGetパッケージをリストアする。実行には[Windows App Runtime 1.8 (x64)](https://learn.microsoft.com/windows/apps/windows-app-sdk/downloads)が要る。

```powershell
. ./scripts/restore-winui3.ps1
```

インストーラーを作るには、Inno Setup 6が要る。できたインストーラーは、Windows App Runtimeがなければ自動でダウンロードしてインストールする。

```powershell
./scripts/bundle-windows.ps1 -SkipArchive -CreateInstaller
```

## CIとリリース

- `.github/workflows/check.yml`: プルリクエストと`main`へのプッシュで、macOSとWindowsのビルドと試験をする。
- `.github/workflows/release.yml`: `v*`タグのプッシュで、macOSの`.dmg`とWindowsのインストーラーを作り、GitHub Releaseにアップロードする。

macOSの配布物には、署名と公証のSecretsが要る。公証は、Apple IDとAPIキーのどちらかを設定する。足りないと`release.yml`は失敗する。`APPLE_CERTIFICATE_P12`と`APPLE_API_KEY_P8`は、Base64にして登録する。

| 用途 | Secrets |
|---|---|
| Developer ID署名 | `APPLE_CERTIFICATE_P12`、`APPLE_CERTIFICATE_PASSWORD`、`APPLE_SIGNING_IDENTITY` |
| 公証（Apple ID） | `APPLE_ID`、`APPLE_TEAM_ID`、`APPLE_APP_PASSWORD` |
| 公証（APIキー） | `APPLE_API_KEY_P8`、`APPLE_API_KEY_ID`、`APPLE_API_ISSUER_ID` |

## ライセンスの一覧を更新する

依存する部品を変えたら、`THIRD_PARTY_LICENSES.txt`を作り直す。古いままだとCIが失敗する。

```bash
python3 scripts/licenses.py
```

```bash
python3 scripts/licenses.py --check
```
