# 音源のプロセスの仕様

サーバーと、音源のプログラム（`soraoto-voicevox`、`soraoto-au`、`soraoto-vst3`など）の間のインターフェースを定める。descriptor、アーカイブ、opcode、ステートの意味は、WASM Plugin（§24.3、§31.16、§69、§70）と同じである。

## 1. 起動の形

| 引数 | 動作 | 使う音源 |
|---|---|---|
| なし | 標準入力が終わるまで、呼び出しに答える | 内蔵 |
| `--describe` | descriptorとアーカイブを標準出力に書いて終わる | すべて |
| `--scan [--force]` | 使えるプラグインの一覧を標準出力に書いて終わる | 外部プラグインのホスト |
| `--plugin <ID> [--bundle <パス>]` | そのプラグインの音源として動く。`--describe`と一緒に使える | 外部プラグインのホスト |

| 環境変数 | 内容 |
|---|---|
| `SORAOTO_HOME` | 音源のフォルダ。枠のファイルは`<枠のID>/<名前>`にある。音源を動かすときと、外部プラグインの`--describe`のときに渡す |
| `SORAOTO_SCAN_CACHE` | スキャン結果のキャッシュのパス。`--scan`のときに渡す |

- 値は、Deterministic CBOR（§61）とする。
- 成功したときの終了コードは0とする。ほかの値は失敗とし、理由を標準エラーに書く。
- 標準エラーは、記録のためだけに使う。

### `--describe`の出力

```text
{ descriptor: Bytes, archive: Bytes }
```

`descriptor`は`PluginDescriptorV1`のCBOR、`archive`は§70.1のZIPとする。

### `--scan`の出力

```text
{
    plugins: List<{
        id, name, vendor, version: String
        kind: "instrument"
        bundle_path: String?      プラグインの場所。AUではnull
        mtime, size: UInt64       場所の更新時刻と大きさ。変わったかを調べるために使う
        args: List<String>?       起動の引数。ないときは--pluginと--bundleを使う
    }>
    blacklist: List<{ path: String, mtime, size: UInt64, reason: String }>
}
```

`blacklist`には、調べられなかったものを入れる。サーバーは、60秒の間に終わらないスキャンを失敗とみなす。

## 2. メッセージ

標準入力と標準出力で、メッセージを両方向に送る。

```text
u32 length        この後のバイト数。little-endian
u8  message[]     §71.2のメッセージ
```

- メッセージは、分割も圧縮もしない。大きさは512 MiBまでとする。超えるか、形が違うときは、サーバーがプロセスを終える。
- 標準出力には、メッセージのほかに何も書いてはならない。
- プロセスは、1つのプログラムの中で複数の実体を持つ。実体の番号はサーバーが決める。

### サーバーからの呼び出し

| 呼び出し | 動作 |
|---|---|
| `CREATE` | 実体を作る |
| `DESTROY` | 実体を消す。答えない |
| 実体の呼び出し（§71.5） | 実体が順に答える |
| `CANCEL` | 待っているか作っている途中の呼び出しをやめ、`-10`を返す |

- 1つの実体は、受け取った順に答える。別の実体は、互いを待たない。
- 圧縮した音の呼び出し（`RENDER_SMALL`、`PROCESS_SMALL`）は届かない。サーバーが、`RENDER`と`PROCESS`の答えを圧縮する。
- `CONFIGURE`には、サーバーが`local`を付ける。値は、同じコンピューターのWebSocketの回線なら`true`、他のデバイスなら`false`とする。Web Playerが付けた値は使わない。
- `SET_FILE`と`RUN_COMMAND`のファイルの`uri`は、サーバーが、このコンピューターのパスに書き換えて渡す。

### 音源からの知らせ

| 知らせ | 内容 |
|---|---|
| `PROGRESS` | 途中の呼び出しの進み具合。`{share: 0..1, title: String}` |
| `SOUND` | ウィンドウで鳴った音（§71.8） |

## 3. 実体の状態

```mermaid
stateDiagram-v2
    [*] --> Initialized: CREATE
    Initialized --> Configured: CONFIGURE
    Configured --> Active: ACTIVATE
    Active --> Processing: START_PROCESSING
    Processing --> Active: STOP_PROCESSING
    Active --> Configured: DEACTIVATE
```

- 状態に合わない呼び出しには`-2`を返す。`Processing`の間は、`CONTROL`を受け付けない。
- `CONFIGURE`は、`Processing`でなければ何度でも受け付け、実体を作り直す。
- `role`が`editor`の実体は、`Active`にならない。
- コマンドと画面の呼び出し（`RUN_COMMAND`、`UI_EVENTS`、`GET_UI_OUTPUT`）と、`user`のステートは、`editor`だけが使える。
- `SET_STATE`は、先に値を調べ、問題があれば何も変えずに`-1`を返す。

## 4. 終了

- プロセスは、標準入力が終わるか、標準出力に書けなくなったら終わる。
- 処理の中で回復できない誤りがあったら、答えずに終わる。サーバーは、待っていた呼び出しに`-2`を返し、次の`CREATE`で始め直す。
- 始めるのをやめる条件は、[サーバーの仕様](server-spec.md#5-音源の一覧と状態)にある。
