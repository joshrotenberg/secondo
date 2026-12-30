#!/usr/bin/env python3
"""A small MCP client for `secondo serve` over stdio.

It speaks newline-delimited JSON-RPC, which is what `secondo serve` reads and
writes. Standard library only.

    with McpClient([secondo_bin, "serve"], env=env, stderr_path=log) as client:
        envelope = client.call_tool("secondo_review", {...}, timeout=700)

`call_tool` returns the tool's `structuredContent`: for secondo's paid tools
and job tools that is the result envelope.
"""

from __future__ import annotations

import json
import queue
import subprocess
import threading
import time
from pathlib import Path
from typing import Any

PROTOCOL_VERSION = "2025-06-18"


class McpError(Exception):
    """The server could not be started, stopped answering or broke protocol."""


class McpTimeout(McpError):
    """No response arrived within the time given."""


class McpClient:
    """One `secondo serve` process and one MCP session on it.

    The object is not safe for concurrent calls. Use one client per thread.
    Closing the client closes the server's stdin. The server then exits and
    stops every job it started.
    """

    def __init__(
        self,
        command: list[str],
        *,
        env: dict[str, str] | None = None,
        cwd: str | Path | None = None,
        stderr_path: str | Path | None = None,
        client_name: str = "secondo-bench",
        client_version: str = "0",
    ) -> None:
        self.command = list(command)
        self.env = env
        self.cwd = str(cwd) if cwd is not None else None
        self.stderr_path = Path(stderr_path) if stderr_path is not None else None
        self.client_name = client_name
        self.client_version = client_version
        self.server_info: dict[str, Any] = {}
        self.notifications: list[dict[str, Any]] = []
        self._proc: subprocess.Popen[str] | None = None
        self._lines: queue.Queue[str | None] = queue.Queue()
        self._reader: threading.Thread | None = None
        self._stderr_file = None
        self._next_id = 0

    # -- lifecycle ---------------------------------------------------------

    def __enter__(self) -> "McpClient":
        self.start()
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def start(self, timeout: float = 30.0) -> dict[str, Any]:
        """Start the server and do the MCP handshake. Returns `serverInfo`."""
        if self._proc is not None:
            raise McpError("client already started")
        if self.stderr_path is not None:
            self.stderr_path.parent.mkdir(parents=True, exist_ok=True)
            self._stderr_file = open(self.stderr_path, "ab")
            stderr: Any = self._stderr_file
        else:
            stderr = subprocess.DEVNULL
        try:
            # No shell: the command is an argument vector.
            self._proc = subprocess.Popen(
                self.command,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=stderr,
                env=self.env,
                cwd=self.cwd,
                text=True,
                encoding="utf-8",
                errors="replace",
                bufsize=1,
            )
        except OSError as err:
            self._close_stderr()
            raise McpError(f"cannot start {self.command[0]}: {err}") from err
        self._reader = threading.Thread(target=self._read_loop, daemon=True)
        self._reader.start()
        try:
            result = self.request(
                "initialize",
                {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {
                        "name": self.client_name,
                        "version": self.client_version,
                    },
                },
                timeout=timeout,
            )
            self.server_info = result.get("serverInfo") or {}
            self.notify("notifications/initialized")
        except McpError:
            self.close()
            raise
        return self.server_info

    def close(self, timeout: float = 15.0) -> None:
        """Close stdin and wait for the server to exit. Kills it if it stays."""
        proc = self._proc
        if proc is None:
            return
        self._proc = None
        try:
            if proc.stdin is not None:
                proc.stdin.close()
        except OSError:
            pass
        try:
            proc.wait(timeout)
        except subprocess.TimeoutExpired:
            proc.terminate()
            try:
                proc.wait(5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        if proc.stdout is not None:
            try:
                proc.stdout.close()
            except OSError:
                pass
        self._close_stderr()

    def _close_stderr(self) -> None:
        if self._stderr_file is not None:
            self._stderr_file.close()
            self._stderr_file = None

    # -- wire --------------------------------------------------------------

    def _read_loop(self) -> None:
        proc = self._proc
        assert proc is not None and proc.stdout is not None
        try:
            for line in proc.stdout:
                self._lines.put(line)
        except (OSError, ValueError):
            pass
        self._lines.put(None)

    def _send(self, message: dict[str, Any]) -> None:
        proc = self._proc
        if proc is None or proc.stdin is None:
            raise McpError("client is not started")
        try:
            proc.stdin.write(json.dumps(message) + "\n")
            proc.stdin.flush()
        except (OSError, ValueError) as err:
            raise McpError(f"server closed its input: {err}") from err

    def notify(self, method: str, params: dict[str, Any] | None = None) -> None:
        message: dict[str, Any] = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            message["params"] = params
        self._send(message)

    def request(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        *,
        timeout: float = 60.0,
    ) -> dict[str, Any]:
        """Send a request and return its `result`. Raises on a JSON-RPC error."""
        self._next_id += 1
        request_id = self._next_id
        message: dict[str, Any] = {"jsonrpc": "2.0", "id": request_id, "method": method}
        if params is not None:
            message["params"] = params
        self._send(message)
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise McpTimeout(f"no response to {method} within {timeout:.0f} s")
            try:
                line = self._lines.get(timeout=remaining)
            except queue.Empty:
                raise McpTimeout(
                    f"no response to {method} within {timeout:.0f} s"
                ) from None
            if line is None:
                raise McpError(f"server exited before answering {method}")
            line = line.strip()
            if not line:
                continue
            try:
                reply = json.loads(line)
            except json.JSONDecodeError:
                continue
            if not isinstance(reply, dict):
                continue
            if "method" in reply and "id" in reply:
                # A request from the server (sampling, roots). Not supported.
                self._send(
                    {
                        "jsonrpc": "2.0",
                        "id": reply["id"],
                        "error": {"code": -32601, "message": "method not found"},
                    }
                )
                continue
            if reply.get("id") != request_id:
                if "method" in reply:
                    self.notifications.append(reply)
                continue
            if reply.get("error") is not None:
                error = reply["error"]
                raise McpError(
                    f"{method} failed: {error.get('code')} {error.get('message')}"
                )
            result = reply.get("result")
            return result if isinstance(result, dict) else {}

    # -- tools -------------------------------------------------------------

    def list_tools(self, timeout: float = 30.0) -> list[dict[str, Any]]:
        return list(self.request("tools/list", timeout=timeout).get("tools") or [])

    def call_tool(
        self, name: str, arguments: dict[str, Any], *, timeout: float = 660.0
    ) -> dict[str, Any]:
        """Call a tool and return its `structuredContent`.

        A tool that returns only text gets its text parsed as JSON when that
        works, and is returned as `{"text": ...}` otherwise.
        """
        result = self.request(
            "tools/call", {"name": name, "arguments": arguments}, timeout=timeout
        )
        return structured_content(result)


def structured_content(result: dict[str, Any]) -> dict[str, Any]:
    """The structured part of a `tools/call` result."""
    structured = result.get("structuredContent")
    if isinstance(structured, dict):
        return structured
    text = "".join(
        part.get("text", "")
        for part in result.get("content") or []
        if isinstance(part, dict) and part.get("type") == "text"
    )
    try:
        parsed = json.loads(text)
    except json.JSONDecodeError:
        parsed = None
    if isinstance(parsed, dict):
        return parsed
    return {"text": text, "isError": bool(result.get("isError"))}


def _main(argv: list[str]) -> int:
    """`mcp_client.py <secondo-bin> LIST` or `<secondo-bin> <tool> <json-args>`."""
    if len(argv) not in (3, 4):
        print(_main.__doc__)
        return 2
    with McpClient([argv[1], "serve"]) as client:
        if argv[2] == "LIST":
            out: Any = client.list_tools()
        else:
            arguments = json.loads(argv[3]) if len(argv) == 4 else {}
            out = client.call_tool(argv[2], arguments)
    print(json.dumps(out, indent=1))
    return 0


if __name__ == "__main__":
    import sys

    raise SystemExit(_main(sys.argv))
