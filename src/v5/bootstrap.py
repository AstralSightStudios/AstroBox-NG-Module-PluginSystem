import base64
from functools import partial
import importlib.util
import inspect
import json
import os
import sys
from types import SimpleNamespace

protocol_stdout = sys.stdout
protocol_stdin = sys.stdin
sys.stdout = sys.stderr
entry = sys.argv[1]
sys.path.insert(0, os.path.dirname(entry))


def send(frame):
    protocol_stdout.write(json.dumps(frame, ensure_ascii=False, allow_nan=False) + "\n")
    protocol_stdout.flush()


def receive():
    line = protocol_stdin.readline()
    return json.loads(line) if line else None


def receive_ok():
    reply = receive()
    if not reply or not reply["ok"]:
        raise RuntimeError(reply["error"] if reply else "host disconnected")
    return reply


MAX_SAFE_INTEGER = (1 << 53) - 1


def encode_wit(value):
    if isinstance(value, bytes):
        return {"$bytes": base64.b64encode(value).decode("ascii")}
    # The catalog has arity only. Keep small ints valid for ordinary WIT
    # number fields, and tag larger ints so they can round-trip through JS.
    if isinstance(value, int) and abs(value) > MAX_SAFE_INTEGER:
        return {"$int": str(value)}
    if isinstance(value, (list, tuple)):
        return [encode_wit(item) for item in value]
    if isinstance(value, dict):
        return {key: encode_wit(item) for key, item in value.items()}
    return value


def decode_wit(value):
    if isinstance(value, list):
        return [decode_wit(item) for item in value]
    if isinstance(value, dict):
        if len(value) == 1:
            if "$bytes" in value:
                return base64.b64decode(value["$bytes"], validate=True)
            if "$int" in value:
                text = value["$int"]
                if not isinstance(text, str):
                    raise TypeError("invalid WIT decimal integer")
                digits = text.removeprefix("-")
                if not digits.isascii() or not digits.isdecimal():
                    raise ValueError("invalid WIT decimal integer")
                return int(text)
        return {key: decode_wit(item) for key, item in value.items()}
    return value


def call_host(method, payload):
    send({"type": "call", "method": method, "payload": payload})
    return receive_ok().get("payload")


def call_wit(method, arity, *args):
    if len(args) != arity:
        raise TypeError(f"{method} expects {arity} positional argument(s)")
    return decode_wit(call_host(method, encode_wit(args)))


class Host:
    def __init__(self):
        with open("/astrobox-runtime/host-catalog.json", encoding="utf-8") as source:
            catalog = json.load(source)
        self._methods = {}
        for interface, functions in catalog.items():
            namespace = SimpleNamespace()
            for name, arity in functions.items():
                method = f"{interface}.{name}"
                self._methods[method] = arity
                setattr(namespace, name.replace("-", "_"), partial(call_wit, method, arity))
            setattr(self, interface.replace("-", "_"), namespace)

    @staticmethod
    def emit(topic, payload=None):
        send({"type": "emit", "topic": topic, "payload": payload})
        receive_ok()

    def call(self, method, payload=None):
        arity = self._methods.get(method)
        if arity is None:
            return call_host(method, payload)
        if not isinstance(payload, (list, tuple)):
            raise TypeError(f"{method} expects {arity} positional argument(s)")
        return call_wit(method, arity, *payload)


def invoke(hook, *args):
    result = hook(*args, host) if hook is not None else None
    if not inspect.isawaitable(result):
        return result
    # Preview 1 has no socketpair for asyncio's selector loop. Coroutine hooks
    # may compose immediate awaitables, but cannot park on an event-loop future.
    iterator = result.__await__()
    try:
        next(iterator)
    except StopIteration as done:
        return done.value
    finally:
        if hasattr(iterator, "close"):
            iterator.close()
    raise RuntimeError("this WASI interpreter does not support suspending async callbacks")


host = None
plugin = None
while (command := receive()) is not None:
    try:
        result = None
        match command["type"]:
            case "load":
                host = Host()
                spec = importlib.util.spec_from_file_location("astrobox_plugin_backend", entry)
                plugin = importlib.util.module_from_spec(spec)
                sys.modules[spec.name] = plugin
                spec.loader.exec_module(plugin)
                send({
                    "type": "exports",
                    "http": callable(getattr(plugin, "on_http_request", None)),
                    "canopus": callable(getattr(plugin, "on_canopus_message", None)),
                    "resource": callable(getattr(plugin, "on_resource_install", None)),
                })
                receive_ok()
                invoke(getattr(plugin, "on_load", None))
            case "event":
                invoke(getattr(plugin, "on_event", None), command["kind"], command["payload"])
            case "web":
                hook = getattr(plugin, "on_web_request", None)
                if hook is None:
                    raise RuntimeError("plugin does not handle web requests")
                result = invoke(hook, command["method"], command["payload"])
            case "http":
                hook = getattr(plugin, "on_http_request", None)
                if not callable(hook):
                    raise RuntimeError("plugin does not handle HTTP requests")
                result = encode_wit(invoke(hook, command["serverId"], decode_wit(command["request"])))
            case "canopus":
                hook = getattr(plugin, "on_canopus_message", None)
                if not callable(hook):
                    raise RuntimeError("plugin does not handle Canopus messages")
                payload = decode_wit(command["payload"])
                result = encode_wit(invoke(hook, command["addr"], command["module"], payload))
            case "resource":
                hook = getattr(plugin, "on_resource_install", None)
                if not callable(hook):
                    raise RuntimeError("plugin does not handle resource installs")
                result = encode_wit(invoke(hook, decode_wit(command["request"])))
            case _:
                raise RuntimeError("invalid AstroBox command")
        send({"type": "reply", "ok": True, "payload": result})
    except Exception as error:
        send({"type": "reply", "ok": False, "error": str(error)[:2048]})
