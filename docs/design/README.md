# 設計書

[仕様書](../specs/README.md)で定めたことを、**どう作るか**（HOW）を書く。

| 設計書 | 内容 | 仕様書 |
|---|---|---|
| [サーバー](server-design.md) | 全体の構成、接続ごとの処理、音源の管理、音のキャッシュ、保存 | [サーバー](../specs/server-spec.md) |
| [他のデバイス](devices-design.md) | 仲介サーバーとの接続、握手、WebRTC、登録の保存、通信量の記録 | [他のデバイス](../specs/devices-spec.md) |
| [トレイ](tray-design.md) | UIとサーバーのスレッド、画面の更新、ウィンドウ | [トレイ](../specs/tray-spec.md) |
| [音源のプロセス](instrument-process-design.md) | 音源のプログラムに共通の部品、ウィンドウの音 | [音源のプロセス](../specs/instrument-process-spec.md) |
| [VST3 / Audio Unit](external-plugins-design.md) | スキャン、ホスト、レンダリング、自動生成UI、ウィンドウ | [VST3 / Audio Unit](../specs/external-plugins-spec.md) |
| [VOICEVOX](voicevox-design.md) | 楽譜への変換、歌う順序、エンジンの共有 | [VOICEVOX](../specs/voicevox-spec.md) |

ファイルから探すときは、[コードマップ](../code-map.md)を使う。

## 書き方

- 方法、内部の構造、ファイルの責務、資源の割り当て、選んだ理由を書く。外から見える動作は仕様書に書き、ここでは繰り返さない。
- 設計書は仕様を変えない。食い違うときは、仕様書に従う。
- 今のコードだけを書く。計画、作業の手順、前の設計は書かない。
- コードを読めば分かることは書かない。複数のファイルにまたがる流れと、コードからは分からない理由を優先する。
