# VST3 / Audio Unit (AU) プラグイン対応 設計書

- **対象マイルストーン**: `0.2.1`
- **親 Issue**: [#7 VST3 / Audio Unit (AU) プラグイン対応の検討・設計](https://github.com/puchinya/soraoto_sound_server/issues/7)
- **前提ベースライン**: `v0.2.0`（WebSocket + WebRTC 遠隔接続 / `protocol::sound::Sound` / `PACKED` 圧縮 / `keep_awake`）
- **関連仕様**: `soraoto_dsl` 仕様 §24.3, §31.16, §51.6, §69, §70, §71

---

## 1. 目的とスコープ

ローカル PC にインストールされている **Audio Unit (AU)**（macOS）および **VST3**（macOS / Windows）プラグインを、`soraoto_sound_server` 経由で `soraotoDSL` Web Player から利用できるようにする。

`v0.2.0` で導入された **WebRTC 遠隔接続（スマホ最大 5 台＋ローカル PC ブラウザ同時接続）** および **スリープ防止常駐（`keep_awake`）** を前提とし、ローカル PC だけでなくモバイル端末からも実用的な帯域・遅延・UX で動作する設計とする。

### フェーズ分け

| フェーズ | 対象 | 内容 |
|---|---|---|
| **Phase 1（macOS 先行・0.2.1 初期）** | macOS AU / macOS VST3（インストゥルメント） | 全件スキャン＋遅延インスタンス化、正規 ID 指定（`server:vst.<id>` / `server:au.<id>`）、`DO.RENDER` によるオフライン発音（`S24` 優先出力）、Web Player 独自 GUI 自動生成＋ローカルネイティブウィンドウ連携、WebRTC 遠隔制御 |
| **Phase 2（クロスプラットフォーム拡張）** | Windows VST3（インストゥルメント） | macOS と共通の VST3 ホストを Windows (`x86_64-pc-windows-msvc`) へ展開、`HWND` ネイティブウィンドウホスト、Inno Setup 同梱 |
| **Phase 3（将来拡張）** | エフェクト | ローカルオーディオデバイスへの低遅延試聴出力、オーディオ入力バス付きエフェクト対応 |

---

## 2. 全体アーキテクチャ

```mermaid
flowchart LR
    subgraph Clients["クライアント (soraotoDSL Web Player)"]
        Local["PC ブラウザ<br/>(127.0.0.1 WebSocket)<br/>Peer.phone = None"]
        Remote["スマホ等<br/>(WebRTC DataChannel)<br/>Peer.phone = Some"]
    end

    subgraph Server["soraoto-sound-server / SoraotoSoundServer"]
        Line["line.rs<br/>(PACKED圧縮 / Soundフィルタ /<br/>接続種別 local/remote 判定)"]
        Catalog["catalog.rs<br/>(動的プラグイン一覧 /<br/>正規ID解決 / スキャンキャッシュ)"]
        Sounds["shelf.rs (Sounds)<br/>(レンダリング結果キャッシュ)"]
    end

    subgraph Scanners["スキャナ (短命・隔離)"]
        AuScan["soraoto-au --scan<br/>(AudioComponent DB)"]
        VstScan["soraoto-vst3 --scan<br/>(moduleinfo.json + 隔離プローブ)"]
    end

    subgraph Hosts["プラグイン専用子プロセス (CREATE時のみ起動)"]
        AuHost["soraoto-au --plugin <id><br/>Main: AppKit NSWindow<br/>Worker: Pipe & AudioUnitRender"]
        VstHost["soraoto-vst3 --plugin <id><br/>Main: NSWindow / HWND<br/>Worker: Pipe & IAudioProcessor"]
        VvHost["soraoto-voicevox<br/>(既存ビルトイン音源)"]
    end

    Local <--> Line
    Remote <--> Line
    Line <--> Catalog
    Line <--> Sounds
    Catalog -.-> AuScan
    Catalog -.-> VstScan
    Catalog --> AuHost
    Catalog --> VstHost
    Catalog --> VvHost
```

### 設計原則

- **対象設定**: `config.yaml` の `vst3` / `au`（既定 `false`、AU は macOS 専用で Windows UI には非表示）がオンになっているフォーマットのみスキャン・公開する。

1. **全件一覧＋遅延インスタンス化**: 有効化されたフォーマットについて `LIST_PLUGINS` は PC にインストール済みの全プラグインを返すが、DLL/dylib のロードと子プロセス起動は実際に使用された（`CREATE` された）プラグインのみ行う。
2. **1 プラグイン = 1 隔離子プロセス**: 外部サードパーティプラグインのクラッシュ・メモリリーク・ハングがサーバー本体や他トラックへ波及しないようにする。
3. **既存プロトコル §71 の最大活用**: Phase 1 では既存の `DO.RENDER`、`UiOutputV1`（`next_timer_ms` / `state_changed`）、`RUN_COMMAND`、`presets`（`.soraotopreset`）、`protocol::sound::Sound`（`S24` + `sound::filter` + `PACKED`）をそのまま活かし、`soraoto_dsl` 側の改修を最小限に抑える。

---

## 3. プラグイン識別子（正規 ID 指定）

### 3.1 曲ファイル（`.soraoto`）での記法

`soraoto_dsl` 仕様 §51.6・§24.3・§70.1 に完全準拠し、音源サーバーの音源は **ドット区切りの一意な正規 ID の完全一致** のみで指定する（プラグイン名による曖昧指定は行わない）。

Web Player の UI 上は `descriptor.name` / `vendor` で表示し、Web Player からトラック／曲へ追加するときは `import` 行の末尾に後置コメント（§55 `// ...`）でプラグイン名を自動付与して、ソースコードの可読性を保つ:

```soraoto
import plugin Vital from "server:vst.56535456697461766974616c00000000" // Vital
import plugin DLS   from "server:au.aumu.646c7320.6170706c" // Apple: DLSMusicDevice
```

### 3.2 正規 ID の定義

| フォーマット | プレフィックス | 正規 ID 形式 | 由来と性質 |
|---|---|---|---|
| **VST3** | `vst.` | `vst.<32桁小文字hex>` | `PClassInfo.cid`（16 バイト `TUID`）。macOS / Windows で同一プラグインは同じ値を持つため、OS をまたいで曲ファイルを共有可能 |
| **AU (macOS)** | `au.` | `au.<type>.<subtype-hex>.<mfr-hex>`（例: `au.aumu.646c7320.6170706c`） | `AudioComponentDescription`（3 つの `OSType` / FourCharCode）。空白（`dls `）や記号（`-NI-`）を含むため、subtype / manufacturer を 8 桁小文字 hex 化して衝突と文字制約を回避 |
| **ビルトイン** | なし | `voicevox` 等（従来通り） | サーバー同梱の実行ファイル |

ドット区切りにすることで以下のメリットが得られる:
- `PluginDescriptorV1.id` の reverse-DNS 文法（`[A-Za-z0-9._-]`）および `plugin://<plugin-id>/<path>` URI にエスケープなしで完全適合
- Windows / macOS の保存フォルダ名（`~/.soraoto_sound_server/resources/plugins/<id>`）にそのまま使える
- 既存の `crates/server/src/program.rs` の ID バリデーションおよび `soraoto_dsl` 側のプロトコルをそのまま利用できる

### 3.3 一致ルールと `soraoto_dsl`（Host）側との境界

- サーバー・Host ともに `LIST_PLUGINS` が返す正規 `id` の完全一致のみで解決する。
- 未インストールの ID が指定された場合は `INVALID_ARGUMENT` を返し、別プラグインで代用しない（仕様 §51.6 準拠）。
- **`soraoto_dsl`（Web Player）側の追従項目**: 音源サーバーのプラグインを曲へ追加する際、`import plugin <Alias> from "server:<id>" // <表示名>` のように後置コメントでプラグイン名を自動付与する（プロトコル変更は不要）。

---

## 4. スキャン・キャッシュ・遅延インスタンス化・省電力

### 4.1 対象フォーマットの有効化設定（`config.yaml` / トレイ設定）

VST3 と AU をスキャン・公開の対象に含めるかは、利用者が設定で個別にオン/オフできる。

- **`config.yaml`（`crates/server/src/config.rs`）**:
  - `vst3: bool`（既定値 `false`、macOS / Windows 共通）: VST3 プラグインを対象にする
  - `au: bool`（既定値 `false`、macOS 専用）: Audio Unit (AU) プラグインを対象にする
  - `Settings` は `deny_unknown_fields` のため `au` フィールド自体は全 OS でデシリアライズ可能とし、macOS 以外では値に関わらず AU をスキャン・公開しない（macOS から設定ファイルを移してもエラーにならない）。
- **既定値をオフにする理由**:
  - VOICEVOX のみ使う環境で初回起動時に大量のサードパーティプラグインをスキャンしたり、iLok 等のライセンス認証ダイアログが意図せず表示されたりするのを防ぐため（`keep_awake` と同じオプトイン方針）。
- **トレイ UI（「設定」タブ）**:
  - macOS: 「VST3 プラグインを使う」「Audio Unit (AU) プラグインを使う」の 2 つのトグルを表示。
  - Windows: 「VST3 プラグインを使う」のみ表示（AU は macOS 専用のため非表示）。
- **即時反映（再起動不要）**:
  - オンにした瞬間: 対象フォーマットのスキャンを実行し、`News::Plugins` で接続中クライアントへ通知。
  - オフにした瞬間: 対象フォーマットの起動中子プロセスを停止して一覧から除外し、`News::Plugins` で通知（CLI 版でも `config.yaml` の同設定がそのまま効く）。

### 4.2 スキャン対象と高速・安全なメタデータ取得

#### AU（macOS）
- `AudioToolbox` の `AudioComponentFindNext` で `componentType == kAudioUnitType_MusicDevice ('aumu')`（将来は `'aufx'` 等も対象）を列挙する。
- `AudioComponentGetDescription` / `AudioComponentCopyName` / `AudioComponentGetVersion` は OS のコンポーネント DB から直接取得でき、**プラグインのバイナリを一切ロードしない**ため、数百件あっても数ミリ秒で安全に完了する。

#### VST3（macOS / Windows）
- 探索パス:
  - macOS: `/Library/Audio/Plug-Ins/VST3`, `~/Library/Audio/Plug-Ins/VST3`（`.vst3` バンドルを再帰探索）
  - Windows: `C:\Program Files\Common Files\VST3`, `%LOCALAPPDATA%\Programs\Common\VST3`（ユーザー設定による追加フォルダも `config.yaml` で将来拡張可能）
- 2 段階メタデータ抽出:
  1. **高速パス（ロードなし）**: バンドル内の `Contents/Resources/moduleinfo.json`（VST 3.7.5+ 標準仕様）が存在する場合、JSON を直接パースして `Classes`（`Category == "Audio Module Class"` かつ `Sub Categories` に `"Instrument"` を含むもの）の `CID`・`Name`・`Vendor`・`Version` を取得する。
  2. **隔離プローブパス（旧 VST3 向け）**: `moduleinfo.json` が無いバンドルのみ、スキャナ子プロセス（`soraoto-vst3 --probe <path>`）を **バンドル単位（タイムアウト付き、例: 10 秒）** で起動し、`GetPluginFactory` → `IPluginFactory2::getClassInfo2` だけ呼んで即終了する。
     - プローブ中にクラッシュまたはタイムアウトしたバンドルは、キャッシュのブラックリストに `(path, mtime, size, reason)` として記録し、次回スキャンでスキップする（更新されれば再試行、トレイ UI の「再スキャン」で強制再試行可能）。

### 4.3 スキャンキャッシュと `LIST_PLUGINS` 軽量化（WebRTC 対応）

保存先: `~/.soraoto_sound_server/resources/plugin-scan-cache.json`

```json
{
  "schema": 4,
  "entries": {
    "au.aumu.646c7320.6170706c": {
      "format": "au",
      "id": "au.aumu.646c7320.6170706c",
      "name": "DLSMusicDevice",
      "vendor": "Apple",
      "version": "1.0.0",
      "kind": "instrument",
      "bundle_path": null,
      "mtime": 0,
      "size": 0,
      "detailed_descriptor": null
    }
  },
  "blacklist": []
}
```

#### WebRTC モバイル回線向けの `LIST_PLUGINS` 肥大化対策
PC に 100〜300 個の VST3 / AU が入っている場合、全プラグインの全パラメータ定義（数百個/プラグイン）を初回 `LIST_PLUGINS` に載せると数 MB 以上になり、スマホのモバイル回線・TURN 経由での初回接続が遅くなる。

- **未起動プラグイン**: `LIST_PLUGINS` では軽量な基本 `descriptor`（`id`, `name`, `vendor`, `version`, `kinds`, `audio_buses`, `event_buses`, `renderer`, `state_targets`, `commands: ["open_editor", ...]`, `parameters: []`）を返す。100 プラグインでも `PACKED` 圧縮後 50 KB 未満に収まる。
- **初回インスタンス化時（`CREATE` / `GET_ARCHIVE`）**: 対象プラグイン専用の子プロセスが起動して本物のパラメータ定義（`parameters`, `units`）とファクトリープリセット（`factory_presets`）を抽出し、キャッシュの `detailed_descriptor` を更新して `News::Plugins` を通知する。2 回目以降は詳細 descriptor がキャッシュ済みになる。

### 4.4 プラグイン子プロセスのライフサイクルと省電力アイドル停止

`v0.2.0` の `keep_awake`（#13）によりサーバーは長時間常駐するため、使われていない VST3 / AU 子プロセスを常駐させ続けないことが重要。

- **起動**: 該当プラグインに対する最初の `CREATE` で `soraoto-au --plugin <id>` または `soraoto-vst3 --plugin <id> --bundle <path>` を 1 プロセス起動する。
- **複数インスタンス（PC ブラウザ＋スマホ最大 5 台の同時接続）**: 同一プラグインに対する複数 `CREATE` は、そのプラグイン子プロセス内で **独立した AU/VST3 インスタンス** として生成する（ステート・ノート状態はインスタンスごとに完全分離）。
- **アイドル自動終了（lazy spin-down）**: アクティブな `instance` 数が 0 になってから一定時間（例: 60 秒）新しい `CREATE` が無ければ、子プロセスを正常終了してメモリ・CPU を解放する（状態は `ready` に戻る）。
- **クラッシュ隔離**: 既存の `MOST_ENDS = 2`（連続 2 回フレーズ未生成のまま落ちたら `stopped`）を踏襲する。

---

## 5. 音声レンダリング（`DO.RENDER`）と WebRTC 帯域最適化

### 5.1 ブロック分割オフラインレンダリング

`soraoto_dsl` 仕様 §31.16 の `RenderRequest` を受け取り、プラグイン子プロセス内でオフラインレンダリングする:

1. **ステート適用**: `request.state` のハッシュが前回と異なる場合のみ、プラグインのステートを復元して内部状態を `reset` する。
2. **イベントタイムライン構築**:
   - `request.notes` から `NoteOn`（`start`, `pitch`, `velocity`）と `NoteOff`（`end`, `pitch`）をサンプル位置で並べる。
     - 整数 MIDI ノート番号に加え、小数の `pitch` はピッチベンドまたは VST3 `NoteExpression` / AU `MusicDeviceStartNote`（Microtuning 対応）へ変換する。
   - `request.notes[*].curves`（§29.6 の表情番号: ピッチベンド・エクスプレッション・モジュレーション等）をサンプル位置のイベントへ変換する。
   - `request.parameters`（`control_hz` ごとのオートメーション配列）をブロック先頭またはサンプルオフセット付きのパラメータ変更へ変換する。
3. **ブロック実行ループ（例: `BLOCK_SIZE = 512` サンプル）**:
   - レイテンシ補正: プラグインの `latency_samples`（上限 10 秒）分だけ先頭をオフセット（`lead` として報告するか、先頭無音を除去して揃える）。
   - フレーズ長 `request.length` に加えて、リリース／リバーブ余韻として `tail` をレンダリングする（`min(tail_samples, 30s)`、ただし連続 0.25 秒以上ピークが `-96 dBFS` 未満になったら早期打ち切りして末尾無音をトリム）。
   - ループ途中で `call.wanted()` をチェックしてキャンセル（`CANCEL`）へ即応し、`call.progress(...)` を適宜報告する。

### 5.2 音の確認（`DO.PROCESS`）

descriptor の `process_modes` は `["offline", "realtime"]` とする。`CONFIGURE` の `process_mode` が `realtime` の実体は、AU では `kAudioUnitProperty_OfflineRender` を 0、VST3 では `processMode` を `kRealtime` にし、`START_PROCESSING` の後の区画ごとに発音する。書き出しと再生は、これまでどおり `offline` の別の実体が `RENDER` で作る。`realtime` の実体では、パラメータを変えるたびにステートを読み直さない（ネイティブ画面を持たず、読み直しが発音に間に合わないため）。

### 5.3 `protocol::sound::Sound` 出力形式と WebRTC 圧縮最適化

`v0.2.0`（PR #14）で導入された [crates/protocol/src/sound.rs](file:///Users/nabeshimamasataka/Documents/git/soraoto_sound_server/crates/protocol/src/sound.rs) の特性:
- `sound::filter()` は `Samples::S16` / `Samples::S24` に **2 次差分予測＋ZigZag 変換＋バイトプレーン並べ替え** を行うため、`pack::pack()`（deflate）との組み合わせで高圧縮になる。
- 一方 `Samples::F32` はバイトプレーン転置のみで差分予測を行わないため、帯域消費が大きい。

そこで VST3 / AU の `render()` は以下の戦略をとる:

1. 出力の全サンプルの絶対値最大 `peak` を走査する（あわせて非有限値 `NaN` / `Inf` を `0.0` にサニタイズし、§31.16 の有限値要件を満たす）。
2. **`peak <= 1.0` の通常ケース**: `[-1.0, 1.0]` を 24-bit 符号付き整数（`-2^23 ..= 2^23 - 1`）へ量子化し、**`Samples::S24`** として返す（ダイナミックレンジ約 144 dB で聴感上完全に可逆レベル、かつ WebRTC 転送量を `F32` 比で大幅削減）。
3. **`peak > 1.0`（0 dBFS 超え）のケース**: クリッピングを防ぐため **`Samples::F32`** へ自動フォールバックする。
4. **モノラル自動縮約**: 左右チャンネルが完全に同一（差が `0.0`）なら 1 チャンネルで返し、転送量を半減する。

### 5.4 キャッシュキー設計

`crates/server/src/sounds.rs` のメモリキャッシュ（`Sounds`）を使う。`RENDER` のキャッシュキーには `FORM`, `p.id`, `p.text("version")`, `files`, `body`（`request.state`・`notes`・`parameters` を含む）がすでに含まれているため、**VST3 / AU のステートが `request.state`（または `SET_FILE` した枠ファイル）に入っていれば、同じフレーズの再レンダリングは自動的にキャッシュから即返却される**。

---

## 6. ステート管理とプリセット連携

### 6.1 `song` ステートのスキーマと 1 MiB 境界（§70.5 / §70.6）

`soraoto_dsl` 仕様 §70.5 により `song` ステートの上限は CBOR で **1 MiB** である。

| サイズ帯 | 保存方式 | `song` ステートの内容 |
|---|---|---|
| **小〜中サイズ（≤ 768 KiB）** | `song` ステートへ直接格納（`Value::Bytes`、`.soraoto` 上は `bytes("...")`） | `{ "format": "au" \| "vst3", "state": <Bytes>, "controller_state": <Bytes?> }` |
| **大サイズ（> 768 KiB、サンプラー等）** | プラグイン専用の書き込み可能ファイル枠 `states`（`writable: true`）へ SHA-256 名で保存し、`SET_FILE`（`asset://<sha256>`）経由で参照 | `{ "format": "au" \| "vst3", "state_file": "<sha256>.bin" }` |

- **WebRTC での利点**:
  - 通常シンセの数 KB〜数十 KB のステートは `PACKED` 圧縮で一瞬で同期される。
  - 数 MB 級の巨大ステートは `states` 枠（PC ローカルの `~/.soraoto_sound_server/resources/plugins/<id>/states/`）に保存され、`asset://<sha256>` 参照により WebRTC 回線を毎回往復しない。
- **ユーザープリセット（§69.9 `.soraotopreset`）**:
  - 既存の `presets/` 機構がそのまま使える。
  - **推奨ワークフロー**: PC のネイティブ画面で音色を作り、Web Player のプリセット保存で `.soraotopreset` として保存 → 外出先のスマホ（WebRTC）からそのユーザープリセットを呼び出してパラメータ微調整＋再生。

---

## 7. GUI アーキテクチャ（2 段構え）

### 7.1 方針まとめ

VST3 / AU の画面映像をブラウザへストリーミング転送する方式は、ノブ操作のカーソルロック・Metal/OpenGL オフスクリーン描画・macOS 画面収録権限・子メニュー／ファイルダイアログの非表示といった互換性問題が大きいため採用しない。

代わりに、**ローカル・遠隔（WebRTC）双方で破綻なく使える 2 段構え**とする:

1. **Web Player 側の自動生成独自 GUI（遠隔・ローカル共通のファーストクラス UI）**
2. **ローカル PC 接続時のネイティブプラグインウィンドウ連携**

### 7.2 動的生成する `/ui/main.soraotoui`（§69 準拠）

対象プラグインの `descriptor`（`parameters`, `units`, `factory_presets`）から、ホスト子プロセスがオンザフライで `/ui/main.soraotoui` を生成し `archive.zip` として返す:

- **ツールバー領域**:
  - `presets`（ファクトリープリセット＋ユーザープリセットの選択・保存・削除）
  - `button { label: @open_editor  run: open_editor() }`（ローカル接続時のみ有効、遠隔 WebRTC 時は無効化＋案内表示）
  - `button { label: "C4"  run: play(60) }`（§69.9 標準アクションによるトラック試聴）
- **パラメータ領域**:
  - `units`（グループ階層）ごとに `tabs` または `group` で整理し、パラメータ型に応じて `knob` / `slider` / `toggle` / `select` を自動配置する。
  - §69.10 の上限（256 KiB / 2,000 部品）に対し、240 KiB / 1,950 部品を予算とする。抽出する最大数（パラメータ 1,024 件、VST3 のプログラム 512 件とプリセットファイル 256 件）は、通常この中に収まり、すべて表示する。超えるときは件数を減らし、その旨を `note` で示す。
  - パラメータは 32 件ごと、プリセットは 48 件ごとにページを分ける。1 段目のパラメータのタブは 12 個までとし、ページが多いときは 2 段目のタブに分ける。
  - ページの見出しは、番号の範囲と先頭の名前（例: `33–64 Cutoff`）とする。§69 には文字列で絞り込む部品がないため、検索には `soraoto_dsl` の仕様拡張が要る。
- **状態表示（`canvas status`）**: プラグイン画面の開閉と、他のデバイスからの接続を示す。言語と文字の色は、Host が `open` / `resize` で知らせるものに従う。

### 7.3 ローカル接続 vs 遠隔 WebRTC 接続の判別

`v0.2.0` の [crates/server/src/line.rs](file:///Users/nabeshimamasataka/Documents/git/soraoto_sound_server/crates/server/src/line.rs#L116-L122) では `Peer` がすでに `phone: Option<Arc<Phone>>` を持っている。

- `line.rs` が `CONFIGURE` をプラグイン子プロセスへ中継する際、`role == "editor"` の要求へサーバー側で `local: peer.phone.is_none()` を付与（または内部メタデータとして伝達）する。
- **ローカル接続（`local == true`）**: `open_editor()` を実行するとローカル PC 上にネイティブウィンドウを開き前面化する。
- **遠隔 WebRTC 接続（`local == false`）**: `open_editor()` は `UNSUPPORTED` または案内メッセージを返し、無人の PC 画面にネイティブウィンドウが勝手に開きっぱなしになることを防ぐ。Web Player 側の独自 GUI（プリセット＋全パラメータ操作）でそのまま編集できる。

### 7.4 ネイティブウィンドウホストと双方向同期（子プロセス構造）

```mermaid
sequenceDiagram
    participant WP as Web Player (editor)
    participant Srv as soraoto-sound-server
    participant Worker as Plugin Child (Worker Thread)
    participant Main as Plugin Child (Main UI Thread)

    WP->>Srv: RUN_COMMAND("open_editor")
    Srv->>Worker: RUN_COMMAND("open_editor")
    Worker->>Main: Dispatch open(instance_id, title)
    Main->>Main: NSWindow / HWND 作成 & IPlugView / NSView アタッチ
    Main->>Main: ウィンドウ表示 & 前面化
    Worker-->>WP: OK (UiOutputV1: next_timer_ms = 250)

    Note over Main: ユーザーがノブ操作 / プリセット選択
    Main->>Worker: パラメータ変更通知 / ステート dirty フラグ

    WP->>Srv: UI_EVENTS([]) / GET_UI_OUTPUT (250ms ポーリング)
    Srv->>Worker: GET_UI_OUTPUT
    Worker-->>WP: actions: [state_changed("song")], next_timer_ms: 250
    WP->>Srv: CONTROL(GET_STATE, "song")
    Srv->>Worker: GET_STATE
    Worker-->>WP: 最新 state (Bytes)
    WP->>WP: 曲の song ステート更新 & 変更フレーズ再レンダリング
```

- **macOS AppKit メインスレッド制約への対応**:
  - `soraoto-au` / `soraoto-vst3` は、メインスレッドで `NSApplication`（`ActivationPolicy::Accessory` 相当で Dock 非表示）のランループを回し、パイプ読取・`RENDER`・制御コマンドはワーカースレッドで処理する。
  - ネイティブウィンドウを開いたときのみ `NSApplication::activateIgnoringOtherApps` で前面表示し、ウィンドウを閉じたら非表示に戻す。
  - Web Player の接続切断や `DESTROY` が来たら、その `instance_id` に紐づくネイティブウィンドウを確実に閉じる。
- **ウィンドウで鳴った音**（仕様§71.8）:
  - 利用者がウィンドウの鍵盤などで鳴らした音は、頼まれなくても、イベント`SOUND`で`editor`を作ったWebSocketの回線へ送る。送るのは音のある区画だけとする。
  - 音は、ウィンドウが開いている間だけ動く専用のスレッド（`crates/plugin/src/window.rs`）が、10 msの区画で、実際の時間に合わせて作る。ワーカースレッドともメインスレッドとも別なので、ステートの読み取りやパラメータの変更で音が途切れない。
  - 別のスレッドが100 msごとにウィンドウを確かめ、閉じていれば音を止める。プラグインを破棄する前には、2つのスレッドが終わるのを待つ。
  - VST3の`process`は、2つのスレッドから同時に呼ばない。曲の再生は止まっていると伝えるので、ホストに同期するシーケンサーが勝手に鳴り出さない。
  - 送るのを待つ音が0.5秒を超えたら、古いものから捨てる（`crates/protocol/src/flow.rs`）。
- **Windows (Phase 2)**:
  - メインスレッドで Win32 メッセージループを回し、`HWND` ウィンドウへ `IPlugView::attached(hwnd, kPlatformTypeHWND)` をアタッチ（Per-Monitor DPI v2 対応 + `IPlugFrame::resizeView` 対応）。

---

## 8. クレート構成・技術選定・ライセンス・署名

### 8.1 クレート構成案

```text
crates/
  plugin/              # 既存: プラグイン子プロセス共通フレームワーク（dynamic descriptor / main-thread hook を拡張）
  plugin-host-common/  # 新規: 共通レンダリングループ、MIDI/曲線→ブロック変換、S24/F32量子化・無音トリム、動的 main.soraotoui 生成、ステート管理
  au/                  # 新規 (macOS専用): soraoto-au バイナリ（AudioToolbox スキャン・AudioUnitRender・Cocoa/AUv3 NSWindow ホスト）
  vst3/                # 新規 (macOS/Windows): soraoto-vst3 バイナリ（moduleinfo.json + 隔離スキャナ・VST3 COM ホスト・IPlugView ホスト）
  server/              # 既存を拡張: catalog.rs（動的スキャン・キャッシュ・正規 ID 管理・アイドル停止・local/remote 伝達）
  tray/                # 既存を拡張: プラグイン一覧のフィルタ/折りたたみ表示（大量 VST3/AU 対応）・再スキャン強化
```

### 8.2 技術選定とライセンス適合（`scripts/licenses.py` 対応）

`v0.2.0` より CI で `python3 scripts/licenses.py --check` が走るため、すべての追加クレートは MIT / Apache-2.0 / BSD 等の許容ライセンスとし、`scripts/licenses.py` の `PROGRAMS` へ `au` / `vst3` を追加して `THIRD_PARTY_LICENSES.txt` を最新化する。

- **AU (macOS)**:
  - OS 標準フレームワーク `AudioToolbox` / `CoreFoundation` / `CoreAudio` / `AppKit` / `CoreAudioKit` を直接 FFI（`objc2` 系クレートはすでに `elwindui` が依存しているため追加依存が最小）。
  - C++/Swift の追加ビルドツールチェーン不要。
- **VST3 (macOS / Windows)**:
  - 純 Rust の VST3 COM ABI バインディング（`vst3` クレート等、MIT / Apache-2.0）を第一候補とする。Steinberg C++ SDK 本体のビルド不要で macOS (arm64/x86_64) と Windows (x64) で統一的にコンパイル可能。
  - ※`vst3` クレートのバージョン・対応 ABI・ライセンスをプロトタイプ着手時に検証する。

### 8.3 macOS Hardened Runtime / 署名・パッケージング

- `soraoto-au` と `soraoto-vst3` は `SoraotoSoundServer.app/Contents/MacOS/` へ同梱して署名する（`scripts/bundle-macos.sh`）。
- **Entitlements の分離**:
  - サーバー本体・`soraoto-voicevox`: 現行 `packaging/macos/entitlements.plist`（`disable-library-validation` のみ）。
  - `soraoto-au` / `soraoto-vst3`: サードパーティ商用プラグイン（JIT スクリプトや独自プロテクションを含む製品）のロード互換性を確保するため、専用の `packaging/macos/entitlements-plugin-host.plist` を設け、`com.apple.security.cs.disable-library-validation` に加えて `com.apple.security.cs.allow-jit` / `com.apple.security.cs.allow-unsigned-executable-memory` の付与を検証する（サーバー本体とは別バイナリのため権限を局所化できる）。
- Windows (Phase 2): `soraoto-vst3.exe` を `scripts/bundle-windows.ps1` および `packaging/windows/SoraotoSoundServer.iss` へ追加。

---

## 9. 実装ステップ（Issue 分割案）

macOS 先行で動くプロトタイプを素早く確認し、段階的に積み上げる:

1. **Step 1 — サーバー動的プラグインカタログ & 有効化設定基盤 (`crates/server`, `crates/plugin`, `crates/tray`)**
   - `config.yaml` に `vst3` / `au`（macOS 専用、既定オフ）設定を追加し、トレイ UI（「設定」タブ：Windows では `au` 非表示）から再起動なしで即時オン/オフ切替できるようにする
   - `App` の固定 `PROGRAMS` を動的カタログへ拡張（`--scan` / `--plugin <id>`、スキャンキャッシュ、ブラックリスト）
   - 正規 ID（`vst.<32桁hex>` / `au.<type>.<subtype-hex>.<mfr-hex>`）の管理と詳細 descriptor の遅延更新
   - 子プロセスのアイドル自動終了（lazy spin-down）
   - `CONFIGURE` への `local`（WebSocket vs WebRTC）フラグ伝達
2. **Step 2 — 共通ホスト処理 & macOS AU ヘッドレスプロトタイプ (`crates/plugin-host-common`, `crates/au`)**
   - `AudioComponentFindNext` による全 AU インストゥルメントの高速スキャン
   - `DLSMusicDevice` / `AUSampler` 等を使った `DO.RENDER` オフライン発音、`Samples::S24` 出力・無音トリム・`latency_samples` 補正
   - `kAudioUnitProperty_ClassInfo` による `song` ステート保存・復元
   - 自動テスト（macOS 標準の `DLSMusicDevice` で実際に波形が出ることを CI / ローカルで検証可能！）
3. **Step 3 — 動的独自 GUI & macOS AU ネイティブエディタウィンドウ (`crates/plugin-host-common`, `crates/au`)**
   - `AUParameterTree` / `FactoryPresets` からのパラメータ・プリセット抽出と動的 `/ui/main.soraotoui` 生成
   - `soraoto-au` のメインスレッド `NSApplication` + `NSWindow`（`AUCocoaViewFactory` / `AUViewController`）ホスト
   - 音色変更検知＋`state_changed` 双方向同期、および遠隔 WebRTC 時の `open_editor` 制御
4. **Step 4 — macOS VST3 プロトタイプ (`crates/vst3`)**
   - `moduleinfo.json` 読取＋隔離プローブスキャナ
   - 純 Rust COM バインディングによる `IComponent` / `IAudioProcessor` / `IEditController` / `IBStream` / `IPlugView`（`NSView`）実装
   - macOS アプリバンドル同梱・専用 entitlements・公証確認
5. **Step 5 — Windows VST3 展開 & トレイ UI 仕上げ (`crates/vst3`, `crates/tray`, CI)**
   - Windows VST3 パス探索・DLL ロード・`HWND` での `IPlugView` ホスト
   - トレイ UI の「音源プラグイン」タブ改善（大量の VST3 / AU があっても見やすいグループ化・検索・件数表示）
   - Windows インストーラ（Inno Setup）同梱・CI テスト・ドキュメント整備
