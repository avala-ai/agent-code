"""Serve the Flutter release with the isolation headers required by Wasm."""

from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

WEB = Path(__file__).resolve().parents[1] / "build" / "web"


class WasmHandler(SimpleHTTPRequestHandler):
    extensions_map = {**SimpleHTTPRequestHandler.extensions_map, ".wasm": "application/wasm"}

    def end_headers(self) -> None:
        self.send_header("Cross-Origin-Opener-Policy", "same-origin")
        self.send_header("Cross-Origin-Embedder-Policy", "require-corp")
        super().end_headers()


if __name__ == "__main__":
    if not (WEB / "index.html").is_file():
        raise SystemExit("Build client/build/web before running with SKIP_BUILD=1.")
    handler = partial(WasmHandler, directory=str(WEB))
    with ThreadingHTTPServer(("127.0.0.1", 9090), handler) as server:
        server.serve_forever()
