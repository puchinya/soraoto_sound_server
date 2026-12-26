# soraoto_sound_server

[soraotoDSL](https://github.com/puchinya/soraoto_dsl)のWeb Playerから、このPCの音源を使うためのサーバー。Rustで書く。

- 音源は、WASM Pluginと同じIFを持つ。WebSocketは、その呼び出しを運ぶ。
- 最初の音源はVOICEVOXの歌。VST3とAUは後で加える。
- `127.0.0.1`だけで待ち受け、利用者が許可したサイトだけが接続できる。

作っている途中で、まだ使えない。要件と設計は[soraoto_dslのIssue 85](https://github.com/puchinya/soraoto_dsl/issues/85)にある。

## 声と実行に要る部品

VOICEVOXの音声モデルと`voicevox_onnxruntime`は、このリポジトリに含めない。利用者が規約に同意したときに、公式の配布元からダウンロードする。作品には「VOICEVOX:キャラクター名」のクレジットが要る。

## ライセンス

[MIT](LICENSE)
