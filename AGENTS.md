# AI Agent Guidelines (`soraoto_sound_server`)

## ディスク容量管理（必須）
- **PR マージ後や Git ブランチを切り替えた際は、必ず `cargo clean` を実行すること**（`target/` のビルド成果物が数 GB〜十数 GB に肥大化してディスク容量を圧迫するのを防ぐため）。

## ライセンスと依存関係
- Cargo の依存関係（`Cargo.toml` / `Cargo.lock`）や `scripts/licenses.py` の対象バイナリを変更した場合は、必ず `python3 scripts/licenses.py` を実行して `THIRD_PARTY_LICENSES.txt` を更新し、`python3 scripts/licenses.py --check` が通ることを確認すること。

## プラグイン設計の前提
- 外部プラグイン（VST3 / AU）はデフォルト OFF（`vst3: false`, `au: false`）、AU は macOS 専用とする。
- 外部プラグインの正規 ID はドット区切り（`vst.<32桁小文字hex>`, `au.<type>.<8桁hex>.<8桁hex>`）のみを使用し、プラグイン名での解決は行わない。
- ローカルリポジトリ内の未追跡ディレクトリ（`.claude/` 等）には触れないこと。
