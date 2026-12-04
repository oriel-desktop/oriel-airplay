# oriel-airplay 的 socket

路径：`$XDG_RUNTIME_DIR/oriel/airplay.sock`（`ORIEL_AIRPLAY_SOCKET` 或 `--socket` 可以改），权限 0600。报文格式和合成器的 socket 相同：每行一个 JSON，请求写 `{"id": …, "do": "…", …}`，回答 `ok` 或 `err`（含 `code` 和 `message`）。`code` 是 `bad-request`、`not-found`、`failed` 之一。不认识的字段算错误。

能连上的程序什么都能做，包括把屏幕发给局域网里的设备。

## 请求

| `do` | 参数 | 回答 |
|---|---|---|
| `hello` | | `service`、`protocol`、`version` |
| `subscribe` | | `null`，随后先发一份现状，再发事件 |
| `status` | | 见下 |
| `set` | `fps`、`bitrate`、`max-height`、`hardware`、`audio`，都可省略 | 新的 `status`。已经开始的投屏不受影响 |
| `discover` | `on` | `null`。开始或停止寻找设备，5 分钟后自动停止，再发一次可以续上 |
| `devices` | | 设备数组 |
| `outputs` | | 屏幕数组：`name`、`description`、`width`、`height` |
| `cast` | `output`，加 `device` 或 `address`（`ip:port`） | 投屏编号。同一台设备上已有的投屏会被替换 |
| `answer` | `cast`、`password` | `null`。回答 `needs-password` |
| `stop` | `cast` | `null` |
| `casts` | | 进行中的投屏 |

### status

| 字段 | 含义 |
|---|---|
| `discovering` | 是否在寻找设备 |
| `mdns` | mDNS 是否可用 |
| `fps` | 每秒帧数，1 到 60 |
| `bitrate` | 每秒比特数 |
| `max-height` | 画面最大高度，更高的屏幕缩小后发送 |
| `hardware` | 是否允许用显卡编码；不可用时自动改用 CPU |
| `audio` | 是否发送声音 |

## 事件

每个事件是一行带 `event` 字段的 JSON。

| `event` | 其余字段 |
|---|---|
| `status` | 同 `status` 的回答 |
| `device` | `id`、`name`、`address`、`model`、`protocols`、`password`。找到或变化时发 |
| `device-gone` | `id` |
| `cast` | 见下 |

`password` 表示设备要密码，只是提示：开始投屏后，设备真要密码时才进入 `needs-password`。

### cast

| 字段 | 含义 |
|---|---|
| `id` | 编号，这次运行内唯一 |
| `output` | 屏幕名字 |
| `device`、`address` | 设备的名字和地址 |
| `protocol` | 目前只有 `airplay` |
| `state` | `connecting`、`needs-password`、`live`、`stopped`、`failed` |
| `size` | 发送的画面宽高，开始前是 `null` |
| `error` | `failed` 时的原因，英文；`needs-password` 时不为空表示上一个密码错了 |

`stopped` 和 `failed` 之后，这次投屏就不再列出。

`needs-password` 要用 `answer` 回答，可以答多次，2 分钟没回答算失败。密码不保存，每次投屏都要重新输入。
