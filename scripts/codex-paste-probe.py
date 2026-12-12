import http.server
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading


def main():
    edolterm, codex = map(lambda path: Path(path).resolve(), sys.argv[1:3])
    with tempfile.TemporaryDirectory(prefix="codex-paste-", dir=Path.cwd().parent) as directory:
        directory = Path(directory)
        requests = directory / "requests.jsonl"
        requests.touch()
        result = directory / "result.txt"

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"data":[],"models":[]}')

            def do_POST(self):
                payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                if self.path.split("?")[0].endswith("/responses"):
                    with requests.open("a", encoding="utf-8") as stream:
                        stream.write(json.dumps(payload) + "\n")
                self.send_response(400)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"error":{"message":"offline paste probe"}}')

        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
            base_url = f"http://127.0.0.1:{server.server_port}/v1"
            (directory / "config.toml").write_text(
                f'''model = "gpt-5.4"
model_provider = "paste_probe"
approval_policy = "never"
sandbox_mode = "read-only"
check_for_update_on_startup = false
windows_wsl_setup_acknowledged = true

[windows]
sandbox = "unelevated"

[model_providers.paste_probe]
name = "Local paste probe"
base_url = "{base_url}"
wire_api = "responses"
requires_openai_auth = false

[projects.'{Path.cwd()}']
trust_level = "trusted"
''',
                encoding="utf-8",
            )
            threading.Thread(target=server.serve_forever, daemon=True).start()
            env = {
                **os.environ,
                "CODEX_HOME": str(directory),
                "EDOLTERM_PASTE_PROBE_CODEX": str(codex),
                "EDOLTERM_PASTE_PROBE_REQUESTS": str(requests),
                "EDOLTERM_PASTE_PROBE_RESULT": str(result),
            }
            env.pop("OPENAI_API_KEY", None)
            args = (["codex_paste_smoke", "--nocapture"] if "--headless" in sys.argv
                    else ["--smoke-test=codex-paste"])
            try:
                proc = subprocess.run(
                    [edolterm, *args], env=env, timeout=110, text=True, capture_output=True,
                    errors="replace",
                )
                print(proc.stdout, end="")
                print(proc.stderr, end="", file=sys.stderr)
                message = result.read_text(encoding="utf-8") if result.exists() else "Missing smoke result"
                print(message)
                if proc.returncode != 0 or not message.startswith("PASS"):
                    raise SystemExit(1)
            finally:
                server.shutdown()


if __name__ == "__main__":
    main()
