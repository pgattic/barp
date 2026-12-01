#!/usr/bin/env python3
"""Boot one test ROM per built-in system in headless Chromium through a real
BARP server, and check that each system actually works end to end.

Per system it checks that:
  * the browser page lists the ROM (folder mapping + extension filter),
  * EmulatorJS downloads the core and the game starts, with no uncaught JS
    errors and no failed requests,
  * the canvas shows a real picture (not one flat colour), and whether it
    animates on its own / reacts to the Start button,
  * a save state can be created, uploaded to BARP, and loaded back,
  * for carts with battery RAM: the .srm uploads and is restored on next boot.

It writes report.html (with screenshots) and report.json to --out.

Usage: run.py --barp PATH --emulatorjs PATH [--out DIR] [--cache DIR]
              [--headed] [SYSTEM ...]
Normally run via `nix run .#system-tests`, which supplies all of that.
"""

from __future__ import annotations

import argparse
import hashlib
import html
import io
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.parse
import urllib.request
import zipfile
from dataclasses import dataclass, field
from pathlib import Path

from PIL import Image
from playwright.sync_api import Page, sync_playwright

HERE = Path(__file__).resolve().parent
MANIFEST = HERE / "roms.json"

USERNAME = "tester"
PASSWORD = "barp-test"
# argon2id hash of PASSWORD. Only ever used by the throwaway test server.
PASSWORD_HASH = (
    "$argon2id$v=19$m=19456,t=2,p=1$YmFycHN5c3RlbXRlc3Q$"
    "2ftVVPbYPMzY37ATFUh4PNaJHuvogY8G96UvvxNOID0"
)

BOOT_TIMEOUT_MS = 120_000
# Errors that only happen because the browser is headless.
HEADLESS_NOISE = ("Wake Lock permission request denied",)
CHROMIUM_ARGS = [
    # Headless Chromium has no GPU; EmulatorJS needs WebGL, so use SwiftShader.
    "--use-angle=swiftshader",
    "--enable-unsafe-swiftshader",
    "--ignore-gpu-blocklist",
    "--autoplay-policy=no-user-gesture-required",
]


# --------------------------------------------------------------------------
# Results
# --------------------------------------------------------------------------

PASS, WARN, FAIL, SKIP = "pass", "warn", "fail", "skip"


@dataclass
class Check:
    name: str
    status: str
    detail: str = ""


@dataclass
class Result:
    system: str
    rom: str
    checks: list[Check] = field(default_factory=list)
    screenshots: list[tuple[str, str]] = field(default_factory=list)
    geometry: dict = field(default_factory=dict)
    errors: list[str] = field(default_factory=list)

    def add(self, name: str, status: str, detail: str = "") -> None:
        self.checks.append(Check(name, status, detail))
        mark = {PASS: "ok", WARN: "WARN", FAIL: "FAIL", SKIP: "skip"}[status]
        print(f"    [{mark:>4}] {name}{': ' + detail if detail else ''}", flush=True)

    @property
    def status(self) -> str:
        statuses = {c.status for c in self.checks}
        for s in (FAIL, WARN, PASS):
            if s in statuses:
                return s
        return SKIP


# --------------------------------------------------------------------------
# ROM fetching
# --------------------------------------------------------------------------


def fetch_rom(entry: dict, cache: Path) -> tuple[str, bytes]:
    """Return (filename, bytes) for a manifest entry, downloading on demand."""
    cached = cache / entry["sha256"]
    if cached.exists():
        data = cached.read_bytes()
    else:
        print(f"  downloading {entry['url']}", flush=True)
        req = urllib.request.Request(entry["url"], headers={"User-Agent": "barp-system-tests"})
        with urllib.request.urlopen(req, timeout=60) as resp:
            data = resp.read()
    digest = hashlib.sha256(data).hexdigest()
    if digest != entry["sha256"]:
        raise RuntimeError(
            f"checksum mismatch for {entry['url']}: expected {entry['sha256']}, got {digest}"
        )
    if not cached.exists():
        cache.mkdir(parents=True, exist_ok=True)
        cached.write_bytes(data)

    member = entry.get("member")
    if member:
        with zipfile.ZipFile(io.BytesIO(data)) as archive:
            return Path(member).name, archive.read(member)
    name = urllib.parse.unquote(entry["url"].rsplit("/", 1)[-1])
    return name, data


# --------------------------------------------------------------------------
# BARP server
# --------------------------------------------------------------------------


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def start_server(barp: Path, emulatorjs: Path, work: Path, port: int) -> subprocess.Popen:
    config = {
        "roms_path": str(work / "roms"),
        "saves_path": str(work / "saves"),
        "emulatorjs_path": str(emulatorjs),
        "port": port,
        "users": {USERNAME: {"password_hash": PASSWORD_HASH}},
    }
    (work / "config.json").write_text(json.dumps(config))
    log = open(work / "barp.log", "wb")
    proc = subprocess.Popen(
        [str(barp), "--config", str(work / "config.json")],
        stdout=log,
        stderr=subprocess.STDOUT,
        env={**os.environ, "RUST_LOG": "barp=info"},
    )
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"barp exited early:\n{(work / 'barp.log').read_text()}")
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/healthz", timeout=1):
                return proc
        except OSError:
            time.sleep(0.2)
    proc.kill()
    raise RuntimeError("barp did not become healthy within 15s")


def encode_path(path: str) -> str:
    return "/".join(urllib.parse.quote(part) for part in path.split("/"))


# --------------------------------------------------------------------------
# Browser helpers
# --------------------------------------------------------------------------


def frame(page: Page) -> Image.Image:
    png = page.locator("#game canvas").first.screenshot()
    return Image.open(io.BytesIO(png)).convert("RGB")


def colour_count(img: Image.Image) -> int:
    colours = img.getcolors(maxcolors=1 << 16)
    return len(colours) if colours is not None else 1 << 16


def same(a: Image.Image, b: Image.Image) -> bool:
    return a.size == b.size and a.tobytes() == b.tobytes()


def boot(page: Page, url: str, boot_log: list[str]) -> str | None:
    """Navigate and wait for EmulatorJS to start. Returns an error or None."""
    boot_log.clear()
    page.goto(url)
    try:
        page.wait_for_function(
            "() => window.EJS_emulator && (window.EJS_emulator.started || window.EJS_emulator.failedToStart)",
            timeout=BOOT_TIMEOUT_MS,
        )
        failed = page.evaluate(
            "() => window.EJS_emulator.failedToStart ? (window.EJS_emulator.textElem?.innerText || 'failed to start') : null"
        )
    except Exception:
        # A failed start fires EmulatorJS's exit event, and player.js then
        # navigates back to the library, destroying the page we were polling.
        if page.url.split("?")[0] != url:
            failed = "player left the page (exit fired during boot)"
        else:
            raise
    if failed:
        detail = next((m for m in boot_log if "Failed to start" in m or "Error" in m), "")
        return f"{failed} {detail}".strip()
    # player.js restores battery saves in EJS_onGameStart; let that settle.
    page.wait_for_timeout(1500)
    return None


def press(page: Page, key: str, hold_ms: int = 200) -> None:
    page.keyboard.down(key)
    page.wait_for_timeout(hold_ms)
    page.keyboard.up(key)


# --------------------------------------------------------------------------
# Per-system test
# --------------------------------------------------------------------------


def test_system(context, base: str, entry: dict, rom_rel: str, work: Path, out: Path) -> Result:
    system = entry["system"]
    result = Result(system=system, rom=entry["name"])
    stem = Path(rom_rel).stem
    save_dir = work / "saves" / USERNAME / system

    # 1. The library browser lists it.
    listing = context.request.get(f"{base}/{encode_path(system)}").text()
    if html.escape(Path(rom_rel).name) in listing:
        result.add("listed in browser", PASS)
    else:
        result.add("listed in browser", FAIL, "ROM missing from folder listing")

    page = context.new_page()
    bad_responses: list[str] = []
    boot_log: list[str] = []
    page.on("console", lambda msg: boot_log.append(msg.text.splitlines()[0][:200]))
    page.on(
        "pageerror",
        lambda err: None
        if any(noise in str(err) for noise in HEADLESS_NOISE)
        else result.errors.append(f"uncaught: {err}"),
    )
    page.on(
        "console",
        # HTTP failures are judged by on_response below (a 404 for a save that
        # does not exist yet is expected), so skip Chromium's copy of them.
        lambda msg: result.errors.append(f"console.{msg.type}: {msg.text}")
        if msg.type == "error" and not msg.text.startswith("Failed to load resource")
        else None,
    )

    def on_response(resp):
        if resp.status < 400:
            return
        # A missing save is the normal first-boot case.
        if resp.status == 404 and "/api/saves/" in resp.url and resp.request.method == "GET":
            return
        bad_responses.append(f"{resp.status} {resp.request.method} {resp.url}")

    page.on("response", on_response)
    play_url = f"{base}/{encode_path(rom_rel)}"

    try:
        # 2. Boot.
        started = time.monotonic()
        error = boot(page, play_url, boot_log)
        if error:
            result.add("boots", FAIL, error)
            return result
        result.add("boots", PASS, f"{time.monotonic() - started:.1f}s")

        # 3. Picture.
        page.wait_for_timeout(2000)
        first = frame(page)
        page.wait_for_timeout(3000)
        idle = frame(page)
        # EmulatorJS default keyboard bindings: Enter = Start, arrows = D-pad.
        press(page, "Enter")
        page.wait_for_timeout(500)
        press(page, "ArrowRight", hold_ms=800)
        page.wait_for_timeout(2500)
        after_input = frame(page)
        for label, img in (("boot", first), ("idle", idle), ("after input", after_input)):
            path = out / f"{system}-{stem}-{label.replace(' ', '-')}.png"
            img.save(path)
            result.screenshots.append((label, path.name))

        colours = max(colour_count(img) for img in (first, idle, after_input))
        if colours <= 1:
            result.add("shows a picture", FAIL, "canvas is a single flat colour")
        else:
            result.add("shows a picture", PASS, f"{colours} colours")

        moved_idle = not same(first, idle)
        moved_input = not same(idle, after_input)
        if entry.get("animated") and not moved_idle:
            result.add("animates", FAIL, "picture frozen; expected an attract/demo loop")
        elif moved_idle or moved_input:
            how = ", ".join(
                s for s, ok in (("on its own", moved_idle), ("after input", moved_input)) if ok
            )
            result.add("picture changes", PASS, how)
        else:
            result.add("picture changes", WARN, "no change on its own or after Start + D-pad; check the screenshots")

        result.geometry = page.evaluate(
            """() => {
              const emu = window.EJS_emulator, c = emu.canvas, gm = emu.gameManager;
              return {
                native: [gm.getVideoDimensions('width'), gm.getVideoDimensions('height')],
                aspect: gm.getVideoDimensions('aspect'),
                canvas: [c.width, c.height],
                css: [parseFloat(c.style.width) || null, parseFloat(c.style.height) || null],
              };
            }"""
        )
        geo = result.geometry
        if geo.get("aspect") and all(geo.get("css") or [None]):
            shown = geo["css"][0] / geo["css"][1]
            if abs(shown / geo["aspect"] - 1) < 0.02:
                result.add("aspect ratio", PASS, f"{shown:.3f} (core reports {geo['aspect']:.3f})")
            else:
                result.add("aspect ratio", FAIL, f"shown at {shown:.3f}, core reports {geo['aspect']:.3f}")
        else:
            result.add("aspect ratio", WARN, f"could not measure: {geo}")

        # 4. Save state round trip.
        supports = page.evaluate("() => window.EJS_emulator.gameManager.supportsStates()")
        if not supports:
            result.add("save state", SKIP, "core reports no save-state support")
        else:
            size = page.evaluate(
                """async () => {
                  const state = window.EJS_emulator.gameManager.getState();
                  await window.EJS_onSaveState({ state });
                  return state.length;
                }"""
            )
            state_file = save_dir / f"{stem}.state1"
            if state_file.exists() and state_file.stat().st_size == size:
                errors_before = len(result.errors)
                page.evaluate("async () => { await window.EJS_onLoadState(); }")
                page.wait_for_timeout(1500)
                if len(result.errors) > errors_before or colour_count(frame(page)) <= 1:
                    result.add("save state", FAIL, "stored, but loading it back broke the game")
                else:
                    result.add("save state", PASS, f"{size} bytes stored and loaded")
            else:
                result.add("save state", FAIL, f"expected {size} bytes at {state_file.name}")

        # 5. Battery save round trip.
        srm_file = save_dir / f"{stem}.srm"
        if not entry.get("sram"):
            result.add("battery save", SKIP, "test ROM has no battery RAM")
        else:
            page.evaluate("async () => { await flushSram(); }")
            if not srm_file.exists() or srm_file.stat().st_size == 0:
                result.add("battery save", FAIL, "flush did not upload an .srm")
            else:
                # Write a recognisable variant, reboot, and confirm the core's
                # save file was replaced with it before the game ran.
                original = srm_file.read_bytes()
                marked = bytes([original[0] ^ 0xA5]) + original[1:]
                srm_file.write_bytes(marked)
                error = boot(page, play_url, boot_log)
                restored = None
                if not error:
                    restored = page.evaluate(
                        """() => {
                          const gm = window.EJS_emulator.gameManager;
                          return Array.from(gm.FS.readFile(gm.getSaveFilePath()));
                        }"""
                    )
                if error:
                    result.add("battery save", FAIL, f"reboot failed: {error}")
                elif restored is not None and bytes(restored) == marked:
                    result.add("battery save", PASS, f"{len(original)} bytes uploaded and restored")
                else:
                    result.add("battery save", FAIL, "uploaded, but not restored on next boot")
    except Exception as exc:  # noqa: BLE001 - report whatever broke
        result.add("harness", FAIL, f"{type(exc).__name__}: {exc}".splitlines()[0])
    finally:
        uncaught = [e for e in result.errors if e.startswith("uncaught")]
        if uncaught:
            result.add("no uncaught JS errors", FAIL, uncaught[0][:200])
        elif result.errors:
            result.add("no uncaught JS errors", WARN, f"{len(result.errors)} console errors")
        if bad_responses:
            result.add("no failed requests", FAIL, "; ".join(bad_responses[:3]))
        page.close()
    return result


def test_failed_boot_keeps_save(pw, env, base: str, entry: dict, rom_rel: str, work: Path) -> Result:
    """A game that fails to start must not overwrite the player's battery save.

    EmulatorJS fires "exit" after a failed start, before any save was restored,
    so a naive exit handler uploads blank save RAM over the real save. Force a
    failed start by disabling WebGL and check the server copy is untouched.
    """
    result = Result(system=entry["system"], rom=f"{entry['name']} (failed boot)")
    srm = work / "saves" / USERNAME / entry["system"] / f"{Path(rom_rel).stem}.srm"
    srm.parent.mkdir(parents=True, exist_ok=True)
    progress = bytes(range(256)) * 64  # stands in for the player's real save
    srm.write_bytes(progress)

    browser = pw.chromium.launch(args=[*CHROMIUM_ARGS, "--disable-webgl", "--disable-3d-apis"], env=env)
    try:
        context = browser.new_context()
        context.request.post(
            f"{base}/login",
            form={"username": USERNAME, "password": PASSWORD, "next": "/"},
            max_redirects=0,
        )
        page = context.new_page()
        play_url = f"{base}/{encode_path(rom_rel)}"
        page.goto(play_url)
        page.wait_for_timeout(8000)
        failed = page.evaluate("() => !!window.EJS_emulator?.failedToStart")
        if not failed:
            result.add("boot fails without WebGL", FAIL, "game started anyway; this check proves nothing")
            return result
        result.add("boot fails without WebGL", PASS)
        if srm.read_bytes() == progress:
            result.add("existing battery save untouched", PASS)
        else:
            result.add("existing battery save untouched", FAIL, "server save was overwritten after a failed boot")
        if page.url == play_url:
            result.add("error stays on screen", PASS)
        else:
            result.add("error stays on screen", FAIL, f"player navigated away to {page.url}")
    finally:
        browser.close()
        srm.unlink(missing_ok=True)
    return result


# --------------------------------------------------------------------------
# Report
# --------------------------------------------------------------------------


def write_report(results: list[Result], out: Path) -> None:
    (out / "report.json").write_text(
        json.dumps(
            [
                {
                    "system": r.system,
                    "rom": r.rom,
                    "status": r.status,
                    "checks": [c.__dict__ for c in r.checks],
                    "geometry": r.geometry,
                    "errors": r.errors,
                }
                for r in results
            ],
            indent=2,
        )
    )
    colour = {PASS: "#1a7f37", WARN: "#9a6700", FAIL: "#cf222e", SKIP: "#6e7781"}
    rows = []
    for r in results:
        checks = "".join(
            f'<li><b style="color:{colour[c.status]}">{c.status}</b> {html.escape(c.name)}'
            f"{' &mdash; ' + html.escape(c.detail) if c.detail else ''}</li>"
            for c in r.checks
        )
        shots = "".join(
            f'<figure><img src="{html.escape(p)}" alt=""><figcaption>{html.escape(label)}</figcaption></figure>'
            for label, p in r.screenshots
        )
        geometry = html.escape(json.dumps(r.geometry)) if r.geometry else ""
        errors = (
            "<details><summary>console errors</summary><pre>"
            + html.escape("\n".join(r.errors))
            + "</pre></details>"
            if r.errors
            else ""
        )
        rows.append(
            f'<section><h2><span style="color:{colour[r.status]}">&#9679;</span> '
            f"{html.escape(r.system)} &middot; {html.escape(r.rom)}</h2>"
            f"<ul>{checks}</ul><div class=shots>{shots}</div><code>{geometry}</code>{errors}</section>"
        )
    (out / "report.html").write_text(
        "<!doctype html><meta charset=utf-8><title>BARP system tests</title>"
        "<style>body{font:14px system-ui;margin:1rem auto;max-width:70rem;padding:0 1rem}"
        "section{border-top:1px solid #ccc;padding:.5rem 0}h2{font-size:1.1rem}"
        ".shots{display:flex;gap:.5rem;flex-wrap:wrap}figure{margin:0}"
        "img{height:160px;image-rendering:pixelated;background:#000}"
        "figcaption{font-size:12px;color:#666}ul{margin:.25rem 0}</style>"
        "<h1>BARP system tests</h1>" + "".join(rows)
    )


# --------------------------------------------------------------------------
# Main
# --------------------------------------------------------------------------


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--barp", type=Path, required=True, help="path to the barp binary")
    parser.add_argument("--emulatorjs", type=Path, required=True, help="EmulatorJS data/ directory")
    parser.add_argument("--out", type=Path, default=Path("target/system-tests"))
    parser.add_argument(
        "--cache",
        type=Path,
        default=Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache")) / "barp-system-tests",
    )
    parser.add_argument("--headed", action="store_true", help="show the browser window")
    parser.add_argument("systems", nargs="*", help="only test these systems (default: all)")
    args = parser.parse_args()

    entries = json.loads(MANIFEST.read_text())["roms"]
    if args.systems:
        unknown = set(args.systems) - {e["system"] for e in entries}
        if unknown:
            parser.error(f"no test ROM for: {', '.join(sorted(unknown))}")
        entries = [e for e in entries if e["system"] in args.systems]

    if args.out.exists():
        shutil.rmtree(args.out)
    args.out.mkdir(parents=True)

    with tempfile.TemporaryDirectory(prefix="barp-system-tests-") as tmp:
        work = Path(tmp)
        rom_paths = []
        for entry in entries:
            name, data = fetch_rom(entry, args.cache)
            rom_dir = work / "roms" / entry["system"]
            rom_dir.mkdir(parents=True, exist_ok=True)
            (rom_dir / name).write_bytes(data)
            rom_paths.append(f"{entry['system']}/{name}")
        (work / "saves").mkdir()

        port = free_port()
        base = f"http://127.0.0.1:{port}"
        server = start_server(args.barp, args.emulatorjs, work, port)
        results: list[Result] = []
        try:
            with sync_playwright() as pw:
                env = dict(os.environ)
                if not args.headed:
                    # With these set, Chromium's ANGLE asks SwiftShader for a
                    # Wayland/X11 surface it cannot provide and WebGL is lost.
                    env.pop("WAYLAND_DISPLAY", None)
                    env.pop("DISPLAY", None)
                browser = pw.chromium.launch(headless=not args.headed, args=CHROMIUM_ARGS, env=env)
                context = browser.new_context(viewport={"width": 960, "height": 720})
                probe = context.new_page()
                if not probe.evaluate("() => !!document.createElement('canvas').getContext('webgl2')"):
                    raise RuntimeError("this browser has no WebGL2, so no core can render")
                probe.close()
                login = context.request.post(
                    f"{base}/login",
                    form={"username": USERNAME, "password": PASSWORD, "next": "/"},
                    max_redirects=0,
                )
                if login.status != 303:
                    raise RuntimeError(f"test login failed with HTTP {login.status}")
                for entry, rom_rel in zip(entries, rom_paths):
                    print(f"\n== {entry['system']}: {entry['name']}", flush=True)
                    results.append(
                        test_system(context, base, entry, rom_rel, work, args.out)
                    )
                browser.close()

                sram_roms = [(e, r) for e, r in zip(entries, rom_paths) if e.get("sram")]
                if sram_roms:
                    entry, rom_rel = sram_roms[0]
                    print(f"\n== {entry['system']}: failed boot must not touch saves", flush=True)
                    results.append(test_failed_boot_keeps_save(pw, env, base, entry, rom_rel, work))
        finally:
            server.terminate()
            server.wait(timeout=10)
            shutil.copy(work / "barp.log", args.out / "barp.log")

    write_report(results, args.out)
    print("\nSummary:")
    for r in results:
        print(f"  {r.status:>4}  {r.system:<10} {r.rom}")
    print(f"\nReport: {(args.out / 'report.html').resolve()}")
    return 1 if any(r.status == FAIL for r in results) else 0


if __name__ == "__main__":
    sys.exit(main())
