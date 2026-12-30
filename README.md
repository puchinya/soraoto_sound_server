# soraoto_sound_server

[soraotoDSL](https://github.com/puchinya/soraoto_dsl)のWeb Playerから、このPCの音源を使うためのサーバー。Rustで書く。

- 音源は、WASM Pluginと同じIFを持つ。WebSocketは、その呼び出しを運ぶ。
- 内蔵音源の VOICEVOX の歌に加え、PC にインストール済みの VST3（macOS / Windows）および Audio Unit（macOS）のインストゥルメント音源を使える（既定はオフ。トレイの「設定」タブまたは `config.yaml` で有効化）。
- `127.0.0.1`だけで待ち受け、利用者が許可したサイトだけが接続できる。
- QRコードで登録したスマホは、外出先からもWebRTCで接続できる。

macOS (Apple silicon) と Windows (x64) に対応している。

## 作って動かす

Rust 1.100.1以上が要る。

```bash
cargo build --release
```

### CLI版

```bash
./target/release/soraoto-sound-server
```

止めるときはCtrl+Cを押す。

### タスクトレイ常駐版（macOS / Windows）

elwinduiのタスクトレイ機能を使い、ウィンドウを出さずにメニューバー／システムトレイに常駐する版も用意している。

```bash
./target/release/soraoto-sound-server-tray
```

#### macOS (`SoraotoSoundServer.app` / `.dmg`)

macOSアプリバンドル（`SoraotoSoundServer.app`、`soraoto-voicevox`・`soraoto-au`・`soraoto-vst3` 同梱・署名済み）および配布用 `.dmg` を作るには次を実行する。

```bash
bash scripts/bundle-macos.sh
open target/release/SoraotoSoundServer.app

# .dmg インストーラ（SoraotoSoundServer.app + /Applications シンボリックリンク）も作る場合
bash scripts/create-dmg-macos.sh
# またはバンドルと同時に生成:
DMG_PATH=target/release/SoraotoSoundServer-macos.dmg bash scripts/bundle-macos.sh
```

#### Windows (`SoraotoSoundServer.exe` / Inno Setup インストーラ)

Windows (x64) では WinUI 3 バックエンドを使うため、初回ビルド前に .NET SDK 8 以降で NuGet パッケージをリストアする。実行には [Windows App Runtime 1.8 (x64)](https://learn.microsoft.com/windows/apps/windows-app-sdk/downloads) が必要で、Inno Setup インストーラ（`SoraotoSoundServer-windows-x64-setup.exe`）は未導入時に自動ダウンロード・インストールする。

```powershell
# WinUI 3 / Win2D の NuGet パッケージを取得し NUGET_PACKAGES を設定
. ./scripts/restore-winui3.ps1

# ビルドして Inno Setup インストーラ（SoraotoSoundServer-windows-x64-setup.exe）を作成（Inno Setup 6 が必要）
./scripts/bundle-windows.ps1 -SkipArchive -CreateInstaller
```

- 左クリックで状態ポップアップ（稼働状態・接続中サイト・許可待ちの承認/拒否・プラグイン状態・許可済みサイト・ログイン時起動とスリープ禁止の切り替え）、右クリックでネイティブメニューが開く。
- 未許可のサイトが接続してきたときは、ブラウザで`/allow`を開かなくても確認コード付きの許可ポップアップが自動で表示され、そのまま「許可 / 拒否」を選べる。
- `SIGNING_IDENTITY="Developer ID Application: ..."` を指定して実行すると、macOS版をHardened Runtime有効で署名する（`.dmg` もタイムスタンプ付きで署名する）。指定しなければad-hoc署名する。
- GitHub Actions（`.github/workflows/check.yml` / `.github/workflows/release.yml`）では macOS と Windows (x64) のビルド・テスト・パッケージ生成を行い、macOS では Secrets に `APPLE_CERTIFICATE_P12`・`APPLE_CERTIFICATE_PASSWORD`・`APPLE_SIGNING_IDENTITY` を設定するとDeveloper ID署名になり、さらに `APPLE_ID`・`APPLE_TEAM_ID`・`APPLE_APP_PASSWORD`（または `APPLE_API_KEY_P8`・`APPLE_API_KEY_ID`・`APPLE_API_ISSUER_ID`）を設定すると `.app` および `.dmg` の公証（notarization）とステープルまで実行する。`v*` タグのプッシュ時は `release.yml` が公証済み macOS `.dmg` と Windows インストーラ（`SoraotoSoundServer-windows-x64-setup.exe`）を GitHub Release にアップロードする。

CLI版・タスクトレイ版ともに、次の引数を受け取る。

| 引数 | 意味 |
|---|---|
| `--port 番号` | 待ち受けるポート。書かなければ`config.yaml`の番号で、初めは47810 |
| `--home フォルダ` | 設定とデータの場所。書かなければ`~/.soraoto_sound_server` |
| `--plugin プログラム` | 使う音源のプログラム。何度でも書ける。書かなければ、サーバーの隣にある`soraoto-voicevox` |

CLI版だけの引数:

| 引数 | 意味 |
|---|---|
| `--pair` | 起動したときに、スマホを登録するQRコードを端末に出す |
| `--code 登録コード` | 中継を使うための登録コードを登録する。一度登録すれば、次からは要らない |
| `--licenses` | ライセンスを表示して終わる |

## Web Playerから使う

1. エクスプローラーのプラグインタブで、「音源サーバー」の「接続」を押す。ポートを変えたときは、先に番号を合わせる。

   ![接続を待つWeb Player](docs/gui/1-connect.png)

2. 「許可の画面を開く」を押し、同じ番号が出ていれば「許可」を押す。次からは自動で接続する。

   ![許可の画面](docs/gui/2-allow.png)

3. 「VOICEVOX」を開き、「声と規約」で音声モデルと歌を作る部品を入れる。規約を読んで同意すると、公式の配布元からダウンロードする。

   ![VOICEVOXの画面](docs/gui/3-voicevox.png)

4. 「歌い方」で声を選び、音符に歌詞を付けて再生する。

VST3とAudio Unitの音源は、Web Playerの音源の画面から、このコンピューターに音源のウィンドウを開ける。そこで鳴らした音は、Web Playerから聞こえる。

ChromeとFirefoxで使える。Safariは、httpsのサイトからPCの中への接続を止める。

## 他のデバイスから使う

1. トレイの「デバイスを追加」を開き、「QRコードを表示」を押す。CLI版では`--pair`を付けて起動する。
2. 追加するデバイスのカメラで読み取ると、Web Playerが開いて接続する。QRコードは5分間、1台だけに使える。
3. 登録されると、コンピューターにデバイスの名前が出る。心当たりがなければ「許可を解除」を押す。

登録したデバイスは、次からQRコードなしで接続できる。同時に使えるのは、初めは2台で、「設定」の「同時接続数」で1〜5台から選べる。180日使わなかったデバイスの登録は消える。許可を解除すると、使っている途中の接続も切れる。

他のデバイスとはWebRTCで、このコンピューターのブラウザーとはWebSocketで接続する。他のデバイスへの音声は圧縮して送り、圧縮の方式は、接続する側のWeb Playerで選ぶ。

- コンピューターがスリープしていると接続できない。次の「スリープを防止する」を使う。
- 通信はデバイスとコンピューターの間で暗号化され、できるだけ直接つなぐ。相手を探すために、仲介サーバー(`link.soraoto.app`)を使う。仲介サーバーは内容を読めない。
- サーバーが仲介サーバーにつなぐのは、登録したデバイスがあるとき、QRコードを出している間、登録コードの登録と状態の確認のときだけである。

回線によっては直接つながらず、中継(TURN)が要る。中継を使うには、配布元から受け取った登録コードを、同じ窓の「中継」か`--code`で登録する。1つの登録コードは1台のコンピューターで使え、別のコンピューターで使うと、前のコンピューターは切断される。中継の今月の使用量と上限も、同じ窓で確認できる。上限があるのは中継だけで、直接の通信は数えない。コードがなくても、直接接続できるときは使える。

接続ごとの通信量は、経路ごとにこのコンピューターに記録し、90日で消す。`config.yaml`の`record_days`で日数を変えられる。

### 開発モード

トレイの設定タブの「開発モード」をオンにすると、他のデバイスとの接続に、開発用の仲介サーバー(`linkdev.soraoto.app`)とサイト(`dev.soraoto.app`)を使う。初めはオフで、切り替えはすぐに効く。CLI版では、`config.yaml`に`development: true`と書いてから起動する。

- 登録コードは、開発用と本番用で別である。それぞれで登録する。
- 登録したデバイスは、登録したときのサイトから使う。もう一方のモードの間は、接続できない。
- 切り替えると、出していたQRコードは使えなくなる。使っている途中の接続は続く。

## スリープを防止する

トレイの「起動中はスリープを防止」をオンにすると、サーバーの起動中は、操作がなくてもコンピューターが自動でスリープしない。初めはオフで、切り替えはすぐに効く。CLI版では、`config.yaml`に`keep_awake: true`と書いてから起動する。サーバーを終了すると元に戻る。

画面の消灯とロックは、ふだんどおり働く。次のスリープは防げない。

- 自分で選んだスリープ
- ノートPCのふたを閉じたときのスリープ
- 電池が少ないとき、または電池で動いているときの、OSによるスリープ

## 保存する場所

| 場所 | 中身 |
|---|---|
| `~/.soraoto_sound_server/config.yaml` | ポート、スリープの禁止、開発モード、同時接続数、音声メモリ、VST3/AU有効設定、許可したサイト |
| `~/.soraoto_sound_server/devices.json` | 登録したデバイスと、その鍵。ほかの人に渡さない |
| `~/.soraoto_sound_server/connections.jsonl` | 他のデバイスの接続ごとの通信量の記録 |
| `~/.soraoto_sound_server/resources/plugin-scan-cache.json` | VST3 / AU のスキャン結果・詳細メタデータキャッシュ・ブラックリスト |
| `~/.soraoto_sound_server/resources/plugins` | 音源ごとの声、部品、プリセット、同意した規約、大容量プラグインステート |

作った音はメモリだけに置き、ディスクには書かない。圧縮して、デバイスごとに分けて持つ。このコンピューターのブラウザーは、合わせて1台と数える。

- 1台が使う量は、トレイの設定タブの「デバイスごとの音声メモリ」か、`config.yaml`の`sound_memory_mb`で、200 MBから1 MB単位で選べる。初めは500 MB。超えると、長く使っていない音から消す。
- 同時接続数は、設定タブの「同時接続数」か、`config.yaml`の`devices`で選べる。
- 接続が切れても、10分は残す。サーバーを終了すると、すべて消える。

Web Playerの「音源サーバー」の設定でも、場所の確認と、許可の取り消しができる。

## 中の作り

| フォルダ | 内容 |
|---|---|
| `crates/protocol` | メッセージ、CBOR、圧縮、音の形 |
| `crates/server` | WebSocket、WebRTC、許可、ダウンロード、音の圧縮とメモリ、音源のプロセスの管理、CLI版 |
| `crates/tray` | elwinduiを使ったタスクトレイ常駐版（`SoraotoSoundServer`） |
| `crates/plugin` | 音源のプログラムを書くための部品。ウィンドウの音もここで作る |
| `crates/plugin-host-common` | 外部プラグイン（VST3 / AU）共通のオフラインレンダリング、ステート管理、動的 `.soraotoui` 生成 |
| `crates/au` | macOS Audio Unit (AU) スキャナ・ホスト（`soraoto-au`） |
| `crates/vst3` | macOS / Windows VST3 スキャナ・ホスト（`soraoto-vst3`） |
| `crates/voicevox` | VOICEVOXの音源 |
| `crates/tone` | 試験用の音源 |

通信の決まりは、soraotoDSLの[仕様§71](https://github.com/puchinya/soraoto_dsl/blob/main/docs/specs/soraotoDSL/spec/12-sound-server.md)にある。

試験:

```bash
cargo test
```

Web Playerとつないだ試験は、`soraoto_dsl`の`engine/host/remote.test.ts`と`web-player/tests/browser/server.spec.ts`にある。2つのリポジトリを同じフォルダに並べ、`cargo build`と`cargo build --release`をしてから動かす。歌う試験は、`local/`に公式の声と部品があるときだけ動く。

## 声と、歌を作る部品

VOICEVOXの音声モデルと`voicevox_onnxruntime`は、このリポジトリに含めない。利用者が規約に同意したときに、公式の配布元からダウンロードする。作品には「VOICEVOX:キャラクター名」のクレジットが要る。画面の「作品に載せるクレジット」からコピーできる。

## ライセンス

[MIT](LICENSE)。配布物に含まれる第三者のソフトとそのライセンスは、[THIRD_PARTY_LICENSES.txt](THIRD_PARTY_LICENSES.txt)にある。どちらも、トレイの「ライセンス」と、CLI版の`soraoto-sound-server --licenses`で見られる。

依存する部品を変えたら、次で作り直す。古いままだとCIが失敗する。

```bash
python3 scripts/licenses.py
```
