# AI Agent Guidelines (`soraoto_sound_server`)

Soraoto DSLのWeb Playerから、このコンピューターの音源を使うためのサーバー（Rust、macOS / Windows）。AIエージェント向けの決まりはこのファイルにまとめる。`CLAUDE.md`と`GEMINI.md`はこのファイルを読み込むだけなので、決まりを書き足さない。

## ドキュメントマップ

全部は読まず、作業に関係するものだけを読む。

| 作業 | 読むもの | 変更したら更新するもの |
|---|---|---|
| 変更する場所を探す | [docs/code-map.md](docs/code-map.md) | ファイルの追加、移動、役割の変更をしたら、同じ文書 |
| ビルド、起動の引数、配布物、リリース | [docs/development.md](docs/development.md) | 同じ文書 |
| 画面と操作 | [docs/usage.md](docs/usage.md) | 同じ文書。特徴や動作環境が変わるなら[README.md](README.md)も |
| 設定と保存する場所 | [docs/configuration.md](docs/configuration.md) | 同じ文書 |
| 動作（何をするか） | [docs/specs/README.md](docs/specs/README.md)から、対象の仕様書 | 同じ仕様書 |
| 内部のしくみ（どう作るか） | [docs/design/README.md](docs/design/README.md)から、対象の設計書 | 同じ設計書 |
| VOICEVOXの音源の説明 | [crates/voicevox/archive/docs/guide.md](crates/voicevox/archive/docs/guide.md) | 同じ文書 |
| 通信 | Soraoto DSLの[仕様§71](https://github.com/puchinya/soraoto_dsl/blob/main/docs/specs/soraotoDSL/spec/12-sound-server.md) | 仕様は`soraoto_dsl`にある。食い違うなら、利用者に確認する |

- 仕様書には外から見える動作（WHAT）、設計書には作り方と理由（HOW）を書く。書き方は、それぞれの`README.md`に従う。
- 動作を変えたら、同じ変更で仕様書を直す。
- 設計書とコードが食い違うときは、コードを今の動作とみなし、設計書を直す。仕様書とコードが食い違うときは、どちらを直すかを利用者に確認する。
- 文書を追加、移動、削除したら、[docs/README.md](docs/README.md)と、`specs/`か`design/`の`README.md`も直す。

## 変更を確認する

CI（`.github/workflows/check.yml`）と同じコマンドで確認する。CIは、ビルドと試験をmacOSとWindowsの両方で行う。

```bash
cargo build --locked --workspace
cargo test --locked --workspace
python3 scripts/licenses.py --check
```

`cargo test -p server`だけを動かすときは、試験用の音源`tone`が要るので、先に`cargo build --workspace`を実行する。

Windowsでは、初回のビルドの前に`. ./scripts/restore-winui3.ps1`を実行する。

## 必ず守ること

- **ディスク容量**: PRのマージ後やGitブランチの切り替え後は、必ず`cargo clean`を実行する。`target/`が数GB〜十数GBに肥大化するため。
- **ライセンス**: 依存関係（`Cargo.toml` / `Cargo.lock`）や`scripts/licenses.py`の対象バイナリを変更したら、必ず`python3 scripts/licenses.py`で`THIRD_PARTY_LICENSES.txt`を更新し、`--check`が通ることを確認する。
- **未追跡のもの**: リポジトリ内の未追跡ディレクトリ（`.claude/`など）には触れない。

## プラグイン設計の前提

- 外部プラグイン（VST3 / AU）はデフォルトOFF（`vst3: false`, `au: false`）とする。AUはmacOS専用とする。
- 外部プラグインの正規IDは、ドット区切り（`vst.<32桁小文字hex>`, `au.<type>.<8桁hex>.<8桁hex>`）だけを使用する。プラグイン名での解決は行わない。

## 画面とREADMEの文言

- 「PC」と書かず「コンピューター」と書く（MacはPCではない）。手元のものは「このコンピューター」、それ以外は「他のコンピューター」とする。
- 接続してくる相手は「デバイス」（「他のデバイス」）と書く。「スマホ」とは書かず、スマートフォンだけを指すときに「スマートフォン」と書く。
- 画面の文言は`crates/tray/strings/`の`ja.ftl`と`en.ftl`に置き、両方を同じ変更で直す。ヘルプの`help.ja.md`と`help.en.md`も同じとする。
- ボタン、見出し、メッセージには、話し言葉でなく製品の用語を使う。

  | 話し言葉 | 製品の用語 |
  |---|---|
  | つなぐ | 接続 |
  | つなぎ直す | 再接続 |
  | （許可の）取り消し | 許可を解除 |
  | 断る | 拒否 |
  | 使う | 使用 |

- 接続の種類は分けて示す。このコンピューターとはWebSocketで、音声は圧縮しない。他のデバイスとはWebRTCで、音声を圧縮する。
- 同じものはWeb Playerと同じ言葉で呼ぶ。全体のルールは[soraoto_dslのAGENTS.md](https://github.com/puchinya/soraoto_dsl/blob/main/AGENTS.md)の「Wording」にある。片方を変えたら、もう片方も合わせる。
