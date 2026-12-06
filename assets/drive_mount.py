"""Runs `colab drivemount` for Colab Deck, surfacing Google's consent URL without opening a surprise browser tab.

Started via the CLI's own Python interpreter:
`<python> -P -c <loader> <this file in base64> --auth=adc --config STATE drivemount -s NAME`

All control lines go to stdout prefixed with `[colab-mcp]`.
"""

import builtins
import errno
import inspect
import sys

CONSENT = "[colab-mcp] drive consent:"
REQUESTED = "[colab-mcp] drive consent requested"
HANDED_OVER = "[colab-mcp] drive consent handed over"
NOT_HANDED_OVER = "[colab-mcp] drive consent not handed over"
CANCELLED = "[colab-mcp] drive mount cancelled"
FAILED = "[colab-mcp] drive consent failed:"
UNSUPPORTED = "[colab-mcp] unsupported colab CLI"

REFUSAL = "Google Drive access was not given"


def say(line):
    sys.stdout.write(line + "\n")
    sys.stdout.flush()


class Cancelled(BaseException):
    """Raised through the CLI's hook so `except Exception` cannot swallow it."""


class Answers:
    """Stdin adapter: `continue` presses Enter; anything else or EOF cancels."""

    def readline(self, *_args):
        line = sys.__stdin__.readline()
        say("")
        if line.strip() == "continue":
            return "\n"
        raise Cancelled()

    def __getattr__(self, name):
        return getattr(sys.__stdin__, name)


def show_consent(uri):
    say("%s %s" % (CONSENT, uri))
    return False


def no_terminal(file, *args, **kwargs):
    if file == "/dev/tty":
        raise OSError(errno.ENXIO, "colab-mcp answers on stdin")
    return builtins.open(file, *args, **kwargs)


class _Channel:
    def __init__(self, channel):
        self._channel = channel
        self.answered = False

    def send(self, message):
        self.answered = True
        return self._channel.send(message)

    def __getattr__(self, name):
        return getattr(self._channel, name)


class _Client:
    def __init__(self, client):
        self._client = client
        self.stdin_channel = _Channel(client.stdin_channel)

    def __getattr__(self, name):
        return getattr(self._client, name)


def refuse(message, client):
    value = {
        "type": "colab_reply",
        "colab_msg_id": message.get("metadata", {}).get("colab_msg_id"),
        "error": REFUSAL,
    }
    reply = client.session.msg("input_reply", {"value": value})
    if "header" in message:
        reply["parent_header"] = message["header"]
    client.stdin_channel.send(reply)


def answering(hook):
    def run(message, client):
        watched = _Client(client)
        if message.get("content", {}).get("request", {}).get("authType") == "dfs_ephemeral":
            say(REQUESTED)
        try:
            handled = hook(message, watched)
        except Cancelled:
            refuse(message, client)
            say(CANCELLED)
            return True
        except Exception as exc:
            refuse(message, client)
            say("%s %s: %s" % (FAILED, type(exc).__name__, exc))
            return True
        if handled and not watched.stdin_channel.answered:
            refuse(message, client)
            say(NOT_HANDED_OVER)
        elif handled:
            say(HANDED_OVER)
        return handled

    return run


def recorded_kernel(session):
    from colab_cli.common import state

    return getattr(state.store.get(session), "kernel_id", None)


def guarded(runtime_class):
    class Runtime(runtime_class):
        def __init__(self, *args, **kwargs):
            session = kwargs.get("session_name")
            if kwargs.get("kernel_id") is None and session:
                kwargs["kernel_id"] = recorded_kernel(session)
            super().__init__(*args, **kwargs)

        @property
        def colab_request_hook(self):
            return self.__dict__.get("_cmcp_hook")

        @colab_request_hook.setter
        def colab_request_hook(self, hook):
            self.__dict__["_cmcp_hook"] = answering(hook) if callable(hook) else hook

    return Runtime


def main():
    try:
        from colab_cli.commands import automation
    except Exception as exc:
        say("%s: colab_cli.commands.automation (%s)" % (UNSUPPORTED, type(exc).__name__))
        return 3
    missing = [
        name
        for name in ("show_drive_auth_url", "ColabRuntime", "run_automation")
        if not callable(getattr(automation, name, None))
    ]
    if missing:
        say("%s: no automation.%s" % (UNSUPPORTED, ", automation.".join(missing)))
        return 3
    parameters = inspect.signature(automation.ColabRuntime).parameters
    unknown = [name for name in ("session_name", "kernel_id") if name not in parameters]
    if unknown:
        say("%s: automation.ColabRuntime takes no %s" % (UNSUPPORTED, ", ".join(unknown)))
        return 3
    try:
        from colab_cli.common import state  # noqa: F401
    except Exception as exc:
        say("%s: colab_cli.common.state (%s)" % (UNSUPPORTED, type(exc).__name__))
        return 3
    automation.show_drive_auth_url = show_consent
    automation.open = no_terminal
    automation.ColabRuntime = guarded(automation.ColabRuntime)
    sys.stdin = Answers()
    try:
        from colab_cli.cli import main as colab
    except Exception as exc:
        say("%s: colab_cli.cli (%s)" % (UNSUPPORTED, type(exc).__name__))
        return 3
    sys.argv[0] = "colab"
    return colab()


if __name__ == "__main__":
    sys.exit(main())
