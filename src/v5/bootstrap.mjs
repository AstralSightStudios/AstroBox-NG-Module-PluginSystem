import * as std from 'qjs:std';

const write = std.out.puts.bind(std.out);
const flush = std.out.flush.bind(std.out);
const read = std.in.getline.bind(std.in);
const send = (frame) => { write(JSON.stringify(frame) + '\n'); flush(); };
const receive = () => {
  const line = read();
  return line === null ? null : JSON.parse(line);
};
for (const level of ['log', 'info', 'warn', 'error', 'debug']) {
  console[level] = (...values) => std.err.puts(values.map(String).join(' ') + '\n');
}

function receiveOk() {
  const reply = receive();
  if (!reply?.ok) throw new Error(reply?.error ?? 'host disconnected');
  return reply;
}

const base64Codes = Uint8Array.from(
  'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/',
  (char) => char.charCodeAt(0),
);
const base64Digits = new Int8Array(128).fill(-1);
base64Codes.forEach((code, digit) => { base64Digits[code] = digit; });
const base64Padding = '='.charCodeAt(0);

function encodeBytes(bytes) {
  const codes = new Uint8Array(Math.ceil(bytes.length / 3) * 4);
  for (let i = 0, j = 0; i < bytes.length; i += 3) {
    const a = bytes[i];
    const b = bytes[i + 1] ?? 0;
    const c = bytes[i + 2] ?? 0;
    codes[j++] = base64Codes[a >> 2];
    codes[j++] = base64Codes[((a & 3) << 4) | (b >> 4)];
    codes[j++] = i + 1 < bytes.length ? base64Codes[((b & 15) << 2) | (c >> 6)] : base64Padding;
    codes[j++] = i + 2 < bytes.length ? base64Codes[c & 63] : base64Padding;
  }
  // Assemble in chunks to bound the argument count and avoid quadratic concatenation.
  const chunks = [];
  for (let i = 0; i < codes.length; i += 8192) {
    chunks.push(String.fromCharCode(...codes.subarray(i, i + 8192)));
  }
  return chunks.join('');
}

function decodeBytes(text) {
  if (typeof text !== 'string' || text.length % 4 !== 0) {
    throw new TypeError('invalid WIT base64 value');
  }
  const padding = text.endsWith('==') ? 2 : text.endsWith('=') ? 1 : 0;
  const end = text.length - padding;
  const bytes = new Uint8Array(text.length / 4 * 3 - padding);
  let bits = 0;
  let count = 0;
  let offset = 0;
  for (let i = 0; i < end; i++) {
    const digit = base64Digits[text.charCodeAt(i)] ?? -1;
    if (digit === -1) throw new TypeError('invalid WIT base64 value');
    bits = (bits << 6) | digit;
    count += 6;
    if (count >= 8) {
      count -= 8;
      bytes[offset++] = bits >> count;
    }
  }
  return bytes;
}

function encodeWit(value) {
  if (value instanceof Uint8Array) return { $bytes: encodeBytes(value) };
  if (typeof value === 'bigint') return { $int: value.toString() };
  if (Array.isArray(value)) return value.map(encodeWit);
  if (value !== null && typeof value === 'object') {
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, encodeWit(item)]));
  }
  return value;
}

function decodeWit(value) {
  if (Array.isArray(value)) return value.map(decodeWit);
  if (value !== null && typeof value === 'object') {
    const entries = Object.entries(value);
    if (entries.length === 1) {
      const [[key, item]] = entries;
      if (key === '$bytes') return decodeBytes(item);
      if (key === '$int') {
        if (typeof item !== 'string' || !/^-?[0-9]+$/.test(item)) {
          throw new TypeError('invalid WIT decimal integer');
        }
        return BigInt(item);
      }
    }
    return Object.fromEntries(entries.map(([key, item]) => [key, decodeWit(item)]));
  }
  return value;
}

function callHost(method, payload) {
  send({ type: 'call', method, payload });
  return receiveOk().payload;
}

function callWit(method, arity, args) {
  if (!Array.isArray(args) || args.length !== arity) {
    throw new TypeError(`${method} expects ${arity} positional argument(s)`);
  }
  return decodeWit(callHost(method, encodeWit(args)));
}

const camelCase = (name) => name.replace(/-([a-z0-9])/g, (_, char) => char.toUpperCase());

function createHost() {
  const source = std.loadFile('/astrobox-runtime/host-catalog.json');
  if (source === null) throw new Error('could not read the AstroBox host catalog');
  const catalog = JSON.parse(source);
  const methods = new Map();
  const host = {
    emit(topic, payload = null) {
      send({ type: 'emit', topic, payload });
      receiveOk();
    },
    call(method, payload = null) {
      const arity = methods.get(method);
      return arity === undefined ? callHost(method, payload) : callWit(method, arity, payload);
    },
  };
  for (const [iface, functions] of Object.entries(catalog)) {
    const namespace = Object.create(null);
    for (const [name, arity] of Object.entries(functions)) {
      const method = `${iface}.${name}`;
      methods.set(method, arity);
      namespace[camelCase(name)] = (...args) => callWit(method, arity, args);
    }
    host[camelCase(iface)] = Object.freeze(namespace);
  }
  return Object.freeze(host);
}

let host;
let plugin;
let command;
while ((command = receive()) !== null) {
  try {
    let payload;
    switch (command.type) {
      case 'load':
        host = createHost();
        plugin = await import(scriptArgs[1]);
        send({
          type: 'exports',
          http: typeof plugin.onHttpRequest === 'function',
          canopus: typeof plugin.onCanopusMessage === 'function',
          resource: typeof plugin.onResourceInstall === 'function',
        });
        receiveOk();
        await plugin.onLoad?.(host);
        break;
      case 'event':
        await plugin.onEvent?.(command.kind, command.payload, host);
        break;
      case 'web':
        if (!plugin.onWebRequest) throw new Error('plugin does not handle web requests');
        payload = await plugin.onWebRequest(command.method, command.payload, host);
        break;
      case 'http':
        if (typeof plugin.onHttpRequest !== 'function') throw new Error('plugin does not handle HTTP requests');
        payload = encodeWit(await plugin.onHttpRequest(command.serverId, decodeWit(command.request), host));
        break;
      case 'canopus':
        if (typeof plugin.onCanopusMessage !== 'function') throw new Error('plugin does not handle Canopus messages');
        payload = encodeWit(await plugin.onCanopusMessage(command.addr, command.module, decodeWit(command.payload), host));
        break;
      case 'resource':
        if (typeof plugin.onResourceInstall !== 'function') throw new Error('plugin does not handle resource installs');
        payload = encodeWit(await plugin.onResourceInstall(decodeWit(command.request), host));
        break;
      default: throw new Error('invalid AstroBox command');
    }
    send({ type: 'reply', ok: true, payload: payload ?? null });
  } catch (error) {
    send({ type: 'reply', ok: false, error: String(error).slice(0, 2048) });
  }
}
