# v5 脚本后端宿主 API

这里的 `host` 是 AstroBox 传给 QuickJS / Python **后端**回调的对象，与 iframe 内的 Web SDK 不同。调用宿主能力仍须在清单中声明所需权限，并经宿主检查。

## 直接调用 WIT 接口

运行时根据 [v5 WIT world](../../wit/main.wit) 的宿主接口生成命名空间；函数接收位置参数，数量和顺序与 WIT 一致。JavaScript 的命名空间与方法用 `camelCase`，Python 用 `snake_case`。例如，`http-server.list-servers` 对应 `host.httpServer.listServers()` 和 `host.http_server.list_servers()`。旧版 UI 元素树、卡片注册及自研 Socket 接口不在 v5 中。原始 TCP/UDP 由组件的 `wasi:sockets@0.3.0` 提供；内置脚本解释器保留 AstroBox 的 WebSocket、HTTP 服务器等接口，不直接导入官方 Socket。

```js
export function onWebRequest(method, payload, host) {
  if (method !== 'platform') throw new Error(`Unknown method: ${method}`);
  return { platform: host.os.platform() };
}
```

```python
def on_web_request(method, payload, host):
    if method != "platform":
        raise ValueError(f"Unknown method: {method}")
    return {"platform": host.os.platform()}
```

动态调用用原始 WIT 名称与位置参数数组，例如 `host.call('os.platform', [])`，类型转换与直接调用相同。兼容旧脚本的 `host.call('os.info')`、`host.call('device.list')` 和 `host.call('device.connected')` 不变，仍可省略第二个参数。`os.info` 返回 `{ platform, arch }`；两个设备别名返回 `{ addr, name }` 的列表，需要 `device` 权限。

宿主调用同步返回；WIT 顶层 `result` 的 `ok` 值直接返回，`err` 抛出 JS `Error` / Python `RuntimeError`。没有返回值时，结果为 `null` / `None`。

## 类型与 JSON 边界

- **记录**是 JS 对象 / Python 字典。字段名在两种语言里都用 `camelCase`，例如 `requestId` 和 `bindAllInterfaces`。`option<T>` 用普通值或 `null` / `None`。
- **枚举**用小写 kebab-case 字符串。**变体**用 `{ tag: 'case-name', val: … }`（Python 为同键字典），无载荷时省略 `val`。嵌套的 WIT `result` 也使用这个结构，`tag` 为 `ok` 或 `err`。
- **字节列表**用 `Uint8Array` / `bytes`；**64 位整数**用 `BigInt` / `int`。脚本桥递归转换这些值，线上分别使用 `{"$bytes":"base64"}` 和 `{"$int":"decimal"}`。Python 的安全范围整数也可以作为 JSON 数字传输；JavaScript 构造大整数时不要先经过 `Number`。
- 转换只用于 WIT 宿主方法和下面的可选类型化回调。`onEvent` / `on_event`、`onWebRequest` / `on_web_request` 和 `host.emit(topic, payload)` 仍使用普通 JSON；这些载荷中的 `$bytes` / `$int` 对象不会被解释。如果需要将字节或大整数发给 Web 界面，请自行转换成双方约定的 JSON 格式。

## 可选回调

入口加载后，运行时先向宿主登记实际实现的可选回调，再运行 `onLoad(host)` / `on_load(host)`。例如可以在 `onLoad` 中启动 HTTP 服务，只有实现 HTTP 回调的插件才应启动服务。可按需提供以下任意组合：

| 用途 | JavaScript 导出 | Python 函数 | 返回值 |
| --- | --- | --- | --- |
| HTTP 服务 | `onHttpRequest(serverId, request, host)` | `on_http_request(server_id, request, host)` | HTTP 响应记录 |
| CanopusConnect 消息 | `onCanopusMessage(addr, module, payload, host)` | `on_canopus_message(addr, module, payload, host)` | 无 |
| 接管资源安装 | `onResourceInstall(request, host)` | `on_resource_install(request, host)` | 安装结果变体 |

**HTTP。** `serverId` 是 `host.httpServer.start(options)`（Python `host.http_server.start(options)`）返回的 `id`。`request` 包含 `method`、`path`、`query`、`headers` 与字节 `body`。响应必须包含 `status`、`headers`（可为空，元素为 `{ name, value }`）和字节 `body`（也可为空）。启动需要 `http-server` 权限；默认只监听回环地址。以下是声明该权限后的 JS 后端：

```js
export function onLoad(host) {
  const server = host.httpServer.start({ port: 0, bindAllInterfaces: false });
  console.log(server.url);
}

export function onHttpRequest(serverId, request, host) {
  return { status: 200, headers: [], body: request.body };
}
```

**CanopusConnect。** 先通过 `host.canopusconnect.listen(addr, module)` 注册监听。收到的 `payload` 是 `text` 或 `binary` 变体，`val` 分别为字符串或字节。

**资源安装。** 资源清单可通过 `ext.pluginInstall` 选择接管安装的插件。请求包含 `requestId`、`resourceId`、`deviceAddr` 等字段，`data` 是资源作者提供的不可信 JSON **文本**。返回 `{ tag: 'queued' }` 表示已入队或安装；`{ tag: 'pass' }` 让宿主照常下载；`{ tag: 'redeem', val: '提示文字' }` 表示需要先核销；`{ tag: 'failed', val: '失败原因' }` 表示安装失败。完整类型见 [HTTP / CanopusConnect](../../wit/deps/astrobox-psys-host-v4.wit) 和[回调与安装记录](../../wit/deps/astrobox-psys-plugin-v4.wit)。

### 安装「其它」资源和拖入的本地文件

在 CreatorConsole 中选择「其它」后，作者必须使用插件清单中的原始 `name` 配置接管，并保留设备、版本。资源清单示例如下，正式包体可省略。

```json
{
  "item": { "id": "com.example.atlas", "restype": "other" },
  "ext": { "pluginInstall": { "plugin": "Atlas", "fallback": "block", "data": { "edition": "2026" } } }
}
```

要同时处理拖入的文件，在**插件**的 `manifest.json` 中增加 `"install_extensions": ["atlas", "atlaspack"]`，并实现上面的安装回调。API Level 4 组件也可以使用该声明并导出 `resource-install`。扩展名取最后一段，忽略大小写，可带前导点，允许 1 到 32 个英文字母、数字、下划线或连字符。宿主保留内置格式。声明后会启用插件的存储目录，不能同时设置 `storage_dirs: false`。

拖入时，宿主在已启用且已加载的安装插件中匹配，多个匹配时由用户选择。每个选中的设备收到一个 `provider === "LocalFile"`、`resourceType === "other"` 的请求。此时 `JSON.parse(request.data)` 包含原文件名 `fileName` 和沙箱路径 `path`，例如 `/cache/drop-xxxx.atlas`。只在本地文件请求中使用这个路径，校验文件内容，不要把文件名拼进路径。临时副本仅在处理期间有效，需要延后处理时请先自行复制。宿主不会把「其它」或本地插件格式交给内置安装器，返回 `pass` 会停止安装。

## 串行执行限制

同一脚本实例一次只执行一个回调。当前回调或宿主调用没有结束时，后续 Web 请求、事件和类型化回调都不能进入这个实例。不要等待只能由同一插件下一次回调触发的操作。

JS 回调可以返回 Promise，但不会因此并行执行。Python 推荐使用普通 `def`；`async def` 只支持立即完成的 awaitable，不能挂起等待事件循环。宿主方法本身都同步返回，无需 `await`。
