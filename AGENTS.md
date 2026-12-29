# AI Agent Guidelines (`soraoto_sound_server`)

## ディスク容量管理（必須）
- **PR マージ後や Git ブランチを切り替えた際は、必ず `cargo clean` を実行すること**（`target/` のビルド成果物が数 GB〜十数 GB に肥大化してディスク容量を圧迫するのを防ぐため）。

## ライセンスと依存関係
- Cargo の依存関係（`Cargo.toml` / `Cargo.lock`）や `scripts/licenses.py` の対象バイナリを変更した場合は、必ず `python3 scripts/licenses.py` を実行して `THIRD_PARTY_LICENSES.txt` を更新し、`python3 scripts/licenses.py --check` が通ることを確認すること。

## プラグイン設計の前提
- 外部プラグイン（VST3 / AU）はデフォルト OFF（`vst3: false`, `au: false`）、AU は macOS 専用とする。
- 外部プラグインの正規 ID はドット区切り（`vst.<32桁小文字hex>`, `au.<type>.<8桁hex>.<8桁hex>`）のみを使用し、プラグイン名での解決は行わない。
- ローカルリポジトリ内の未追跡ディレクトリ（`.claude/` 等）には触れないこと。

## 画面とREADMEの文言
- 「PC」と書かず「コンピューター」と書く（MacはPCではない）。手元のものは「このコンピューター」、それ以外は「他のコンピューター」とする。
- 接続してくる相手は「デバイス」（「他のデバイス」）と書く。「スマホ」とは書かず、スマートフォンだけを指すときに「スマートフォン」と書く。
- ボタン、見出し、メッセージには、話し言葉でなく製品の用語を使う。「つなぐ」は「接続」、「つなぎ直す」は「再接続」、許可の「取り消し」は「許可を解除」、「断る」は「拒否」、「使う」は「使用」とする。
- 接続の種類は分けて示す。このコンピューターとは WebSocket で、音声は圧縮しない。他のデバイスとは WebRTC で、音声を圧縮する。
- 同じものは Web Player と同じ言葉で呼ぶ。全体のルールは [soraoto_dsl の AGENTS.md](https://github.com/puchinya/soraoto_dsl/blob/main/AGENTS.md) の「Wording」にある。片方を変えたら、もう片方も合わせる。
