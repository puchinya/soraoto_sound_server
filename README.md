# soraoto_sound_server

[![check](https://github.com/puchinya/soraoto_sound_server/actions/workflows/check.yml/badge.svg?branch=main)](https://github.com/puchinya/soraoto_sound_server/actions/workflows/check.yml)
[![Release](https://img.shields.io/github/v/release/puchinya/soraoto_sound_server)](https://github.com/puchinya/soraoto_sound_server/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

[Soraoto DSL](https://github.com/puchinya/soraoto_dsl)のWeb Playerから、このコンピューターの音源を使うためのサーバーです。macOSのメニューバー、またはWindowsのシステムトレイに常駐します。

![Web PlayerのVOICEVOXの画面](docs/gui/3-voicevox.png)

## 特徴

- **VOICEVOXの歌**: 音符に歌詞を付けて、VOICEVOXの声で歌わせられます。
- **VST3 / Audio Unit**: このコンピューターにインストールしたインストゥルメントを使えます（初めはオフ）。
- **他のデバイスからの接続**: QRコードで登録したスマートフォンなどから、外出先でも使えます。
- **許可したサイトだけが接続**: `127.0.0.1`だけで待ち受け、許可していないサイトからの接続は確認します。

## 動作環境

| | 対応 |
|---|---|
| macOS | 13以降（Apple silicon） |
| Windows | x64 |
| ブラウザー | Chrome、Firefox（Safariでは、このコンピューターの音源に接続できません） |

Audio Unitを使えるのは、macOSだけです。

## インストール

[最新のリリース](https://github.com/puchinya/soraoto_sound_server/releases/latest)からダウンロードします。

- **macOS**: `SoraotoSoundServer-macos.dmg`を開き、`SoraotoSoundServer`を`Applications`にドラッグします。
- **Windows**: `SoraotoSoundServer-windows-x64-setup.exe`を実行します。

ソースからビルドする方法は、[開発](docs/development.md)にあります。

## 使い方

1. SoraotoSoundServerを起動します。
2. Web Playerのエクスプローラーのプラグインタブで、「音源サーバー」の「接続」を押します。
3. 自動で開くウィンドウに、Web Playerと同じ番号が出ていることを確認し、「許可」を押します。次からは自動で接続します。
4. 「VOICEVOX」を開き、「声と規約」で音声モデルと歌を作る部品を入れます。
5. 「歌い方」で声を選び、音符に歌詞を付けて再生します。

画面付きの手順、VST3 / Audio Unit、他のデバイスからの接続は、[使い方](docs/usage.md)にあります。

## ドキュメント

| ドキュメント | 内容 |
|---|---|
| [使い方](docs/usage.md) | 接続、音源、他のデバイス、中継、スリープの防止 |
| [設定](docs/configuration.md) | 「設定」タブ、`config.yaml`、保存する場所 |
| [開発](docs/development.md) | ビルド、フォルダの構成、試験、配布物、リリース |
| [コードマップ](docs/code-map.md) | 変更する場所と試験の索引 |
| [仕様書](docs/specs/README.md) | 何をするか |
| [設計書](docs/design/README.md) | どう作るか |

## 開発に参加する

不具合の報告と要望は、[Issues](https://github.com/puchinya/soraoto_sound_server/issues)へお願いします。プルリクエストを送る前に、`cargo test`が通ることを確認してください。

## ライセンス

[MIT License](LICENSE)です。配布物に含まれる第三者のソフトウェアのライセンスは、[THIRD_PARTY_LICENSES.txt](THIRD_PARTY_LICENSES.txt)にあります。どちらも、トレイの「ライセンス」で見られます。

VOICEVOXの音声モデルと`voicevox_onnxruntime`は、このリポジトリにも配布物にも含まれません。規約に同意したときに、公式の配布元からダウンロードします。作品には「VOICEVOX:キャラクター名」のクレジットが必要です。
