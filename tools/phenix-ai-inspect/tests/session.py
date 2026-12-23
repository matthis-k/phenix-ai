"""One MCP session with the real server and the real phenix-agent.

usage: session.py INSPECTOR [ARGUMENT...]
"""

import json
import subprocess
import sys
import tempfile
from pathlib import Path


class Client:
    def __init__(self, *command):
        self.process = subprocess.Popen(
            command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True
        )
        self.last = 0
        self.ask(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "session-test", "version": "1"},
            },
        )
        self.send({"method": "notifications/initialized"})

    def send(self, message):
        self.process.stdin.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
        self.process.stdin.flush()

    def ask(self, method, params):
        self.last += 1
        self.send({"id": self.last, "method": method, "params": params})
        for line in self.process.stdout:
            answer = json.loads(line)
            if answer.get("id") == self.last:
                assert "error" not in answer, answer
                return answer["result"]
        raise AssertionError(f"the server exited during {method}")

    def call(self, tool, /, **arguments):
        """(succeeded, text)"""
        result = self.ask("tools/call", {"name": tool, "arguments": arguments})
        return not result.get("isError"), result["content"][0]["text"]


def session(command, scenarios):
    client = Client(*command, "--scenarios", str(scenarios))

    ok, _ = client.call("inspect", topic="state")
    assert not ok, "nothing runs yet"

    ok, text = client.call("act", steps=[{"do": "prompt", "text": "ab"}])
    assert ok and json.loads(text)["state"]["answer"] == "fake: abab", text

    _, text = client.call("inspect", topic="graph")
    graph = json.loads(text)
    paths = {process["path"] for process in graph["processes"]}
    ends = {end[0] for c in graph["connections"] for end in (c["from"], c["to"])}
    assert ends and ends <= paths, "every connection joins known processes"
    _, text = client.call("inspect", topic="events")
    assert "tool_call" in {event["sessionUpdate"] for event in json.loads(text)}

    for steps in ([{"do": "restart"}], [{"do": "prompt", "txt": "ab"}]):
        ok, text = client.call("act", steps=steps)
        assert not ok, text

    # Neither a test that cannot fail nor one that does not hold is saved.
    for expect in (None, {"turns": 77}, {"trns": {"not": 1}}):
        ok, text = client.call("save_scenario", name="turn", description="x", expect=expect)
        assert not ok, text
    ok, text = client.call("save_scenario", name="../turn", description="x", expect={"turns": 1})
    assert not ok, "a scenario stays in its directory"
    assert list(scenarios.iterdir()) == [], "a refused scenario leaves nothing behind"

    turn = {"name": "turn", "description": "A turn ends", "expect": {"stop": "end_turn"}}
    ok, text = client.call("save_scenario", **turn)
    assert ok, text
    ok, text = client.call("save_scenario", **turn)
    assert not ok, "an existing scenario is only replaced on request"
    ok, text = client.call("replay_scenario", name="turn")
    assert ok, text

    ok, _ = client.call("start", profile="advanced", files={"../escape": "x"})
    assert not ok, "files stay in the workspace"
    ok, text = client.call("start", profile="local", durable=True)
    assert ok and json.loads(text)["turns"] == 0, text

    client.process.stdin.close()
    assert client.process.wait(timeout=20) == 0


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        session(sys.argv[1:], Path(directory))
    print("phenix-ai-inspect session: PASS")
