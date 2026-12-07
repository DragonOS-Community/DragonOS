#!/usr/bin/env python3
"""External functional acceptance for one dedicated CubeSandbox browser guest."""

import argparse
from contextlib import suppress
from http.client import HTTPException
import json
from pathlib import Path
import secrets
import signal
import struct
import time
from urllib.error import URLError
from urllib.parse import parse_qsl, urlencode, urlsplit, urlunsplit
from urllib.request import ProxyHandler, build_opener

TITLE = "DragonOS browser acceptance"
FIND_FRAME_COLOR = """([red, green, blue]) => {
    const canvas = document.querySelector('#noVNC_container canvas');
    if (!canvas || !canvas.width || !canvas.height) return false;

    const context = canvas.getContext('2d');
    const box = canvas.getBoundingClientRect();
    const pixels = context.getImageData(0, 0, canvas.width, canvas.height).data;
    for (let y = 130; y < canvas.height - 35; y += 48) {
        for (let x = 35; x < canvas.width - 35; x += 48) {
            const offset = 4 * (y * canvas.width + x);
            if (pixels[offset] !== red || pixels[offset + 1] !== green ||
                pixels[offset + 2] !== blue) continue;

            const viewX = box.left + x * box.width / canvas.width;
            const viewY = box.top + y * box.height / canvas.height;
            if (document.elementFromPoint(viewX, viewY) === canvas) {
                return [viewX, viewY];
            }
        }
    }
    return false;
}"""


def read_http(http, url, timeout, limit):
    # urllib's timeout applies per socket operation, so cap the whole request.
    def timed_out(_signum, _frame):
        raise TimeoutError("HTTP request deadline exceeded")

    previous = signal.signal(signal.SIGALRM, timed_out)
    signal.setitimer(signal.ITIMER_REAL, timeout)
    try:
        with http.open(url, timeout=timeout) as response:
            if response.status != 200:
                raise ValueError(f"unexpected HTTP status {response.status}")
            body = response.read(limit + 1)
            if len(body) > limit:
                raise ValueError("response exceeds size limit")
            return body
    except HTTPException as error:
        raise OSError(f"HTTP protocol error: {error}") from error
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)


def discover(http, base_url, timeout):
    deadline = time.monotonic() + timeout
    last_error = "no response"
    while (remaining := deadline - time.monotonic()) > 0:
        try:
            version = json.loads(read_http(http, base_url + "/cdp/json/version", min(2, remaining), 65536))
            if isinstance(version, dict) and all(
                isinstance(version.get(key), str) and version[key]
                for key in ("Browser", "webSocketDebuggerUrl")
            ):
                return version
            last_error = "missing Browser or webSocketDebuggerUrl"
        except (URLError, OSError, ValueError) as error:
            last_error = str(error)
        time.sleep(max(0, min(1, deadline - time.monotonic())))
    raise TimeoutError(f"CDP discovery timed out ({last_error})")


def check_viewer(http, url, timeout):
    if b"noVNC" not in read_http(http, url, timeout, 1024 * 1024):
        raise RuntimeError("expected the noVNC viewer page")


def first_document_viewport(page):
    size = page.evaluate("window.initialViewport")
    if not size or len(size) != 2 or min(size) <= 0:
        raise RuntimeError(f"invalid viewport at first document script: {size}")
    return {"initial_viewport": size}


def validate_fixture(page, response):
    if response is None or response.status != 200 or page.title() != TITLE:
        raise RuntimeError("unexpected fixture response")


def interact_cdp(page, output):
    button = page.get_by_role("button", name="Run", exact=True)
    button.click()
    page.get_by_role("button", name="Clicked", exact=True).wait_for()
    page.screenshot(path=output / "cdp.png")


def check_cdp(page, fixture_url, output, on_document=None):
    validate_fixture(page, page.goto(fixture_url))
    if on_document:
        on_document(page)
    interact_cdp(page, output)


def check_responsive(page, fixture_url, output, timeout_ms):
    from playwright.sync_api import Error

    token = secrets.token_hex(12)
    url = urlsplit(fixture_url)
    query = [(key, value) for key, value in parse_qsl(url.query, keep_blank_values=True)
             if key != "responsive"]
    fixture_url = urlunsplit(url._replace(query=urlencode([*query, ("responsive", token)])))
    image_requests, image_responses = [], []

    def on_request(request):
        if request.resource_type == "image" and request.redirected_from is None:
            image_requests.append(request.url)

    def on_response(response):
        request = response.request
        if request.resource_type != "image":
            return
        while request.redirected_from is not None:
            request = request.redirected_from
        image_responses.append((request.url, response.status))

    page.on("request", on_request)
    page.on("response", on_response)
    errors = []
    dimensions = None
    try:
        response = page.goto(fixture_url, wait_until="domcontentloaded")
        try:
            png = page.screenshot(path=output / "first-responsive.png", timeout=timeout_ms)
            if png[:16] != b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR" or len(png) < 24:
                raise ValueError("invalid PNG")
            dimensions = list(struct.unpack_from(">II", png, 16))
            if min(dimensions) == 0:
                raise ValueError("zero-size PNG")
        except (Error, OSError, ValueError) as error:
            errors.append(f"first screenshot: {error}")
        validate_fixture(page, response)
        try:
            page.wait_for_function("window.firstImage", timeout=timeout_ms)
        except Error as error:
            errors.append(f"initial image: {error}")
        viewport, image, sources = page.evaluate(
            "[window.initialViewport, window.firstImage ?? null, window.responsiveImages ?? {}]"
        )
        images = {url: size for size, url in sources.items()}
        requests = [images[url] for url in image_requests if url in images]
        responses = [[images[url], status] for url, status in image_responses if url in images]
        if not viewport or viewport[0] < 800 or viewport[1] <= 0:
            errors.append(f"unexpected first document viewport: {viewport}")
        if set(requests) != {"wide"} or ["wide", 200] not in responses or image != "wide":
            errors.append("expected only a wide image request and a successful wide image load")
        return {
            "status": "failed" if errors else "passed",
            "initial_viewport": viewport,
            "image_requests": requests,
            "image_responses": responses,
            "first_image": image,
            "png_dimensions": dimensions,
            **({"error": "; ".join(errors)} if errors else {}),
        }
    finally:
        page.remove_listener("request", on_request)
        page.remove_listener("response", on_response)


def check_novnc(playwright, guest, viewer_url, output, timeout_ms):
    from playwright.sync_api import Error

    guest.reload()
    guest.bring_to_front()
    browser = playwright.chromium.launch(timeout=timeout_ms)
    try:
        viewer = browser.new_page(viewport={"width": 1280, "height": 850})
        viewer.set_default_timeout(timeout_ms)
        viewer.goto(viewer_url + "?autoconnect=true&resize=scale&path=%2Fwebsockify")
        canvas = viewer.locator("#noVNC_container canvas")
        canvas.wait_for()
        x, y = viewer.wait_for_function(FIND_FRAME_COLOR, arg=[64, 80, 128]).json_value()
        viewer.mouse.move(x, y)
        guest.wait_for_function("window.inputEvents.includes('motion')")
        viewer.mouse.down()
        viewer.mouse.up()
        guest.wait_for_function("window.inputEvents.includes('click')")
        viewer.keyboard.press("a")
        guest.wait_for_function("window.inputEvents.includes('a')")
        viewer.wait_for_function(FIND_FRAME_COLOR, arg=[48, 112, 80])
        viewer.screenshot(path=output / "novnc.png")
        return {
            "frame": canvas.evaluate("canvas => [canvas.width, canvas.height]"),
            "input": guest.evaluate("window.inputEvents"),
        }
    finally:
        with suppress(Error):
            browser.close()


def open_guest_page(browser):
    if not browser.contexts:
        raise RuntimeError("CDP guest has no browser context")
    return browser.contexts[0].new_page()


def run(args):
    from playwright.sync_api import Error, sync_playwright

    results = {}
    start = time.monotonic()
    http = build_opener(ProxyHandler({}))
    base_url = args.base_url.rstrip("/")
    viewer_url = base_url + "/novnc/vnc.html"
    timeout_ms = args.timeout * 1000

    def stage(name, operation, *parameters):
        started = time.monotonic()
        try:
            value = operation(*parameters)
            result = {"status": "passed"}
        except (Error, OSError, RuntimeError, ValueError) as error:
            value = None
            result = {"status": "failed", "error": str(error)}
        results[name] = {
            **result,
            "elapsed_seconds": round(time.monotonic() - started, 3),
        }
        return value

    version = stage("cdp_discovery", discover, http, base_url, args.timeout)
    results["cdp_discovery"]["since_probe_start_seconds"] = round(time.monotonic() - start, 3)
    stage("novnc_http", check_viewer, http, viewer_url, min(5, args.timeout))
    results["cdp_connect"] = {"status": "blocked"}
    results["cdp_page"] = {"status": "blocked"}
    results["novnc_input"] = {"status": "blocked"}
    if args.first_check:
        results["first_" + args.first_check] = {"status": "blocked"}
    if version:
        results["cdp_discovery"]["browser"] = version["Browser"]
        with sync_playwright() as playwright:
            browser = stage(
                "cdp_connect",
                lambda: playwright.chromium.connect_over_cdp(
                    version["webSocketDebuggerUrl"], timeout=timeout_ms
                ),
            )
            if browser:
                page = stage("cdp_page", open_guest_page, browser)
                if page:
                    try:
                        page.set_default_timeout(timeout_ms)
                        if args.first_check == "blank":
                            stage("first_blank", lambda: page.screenshot(path=args.output_dir / "first-blank.png"))
                        def record_viewport(page):
                            evidence = stage("first_document", first_document_viewport, page)
                            if evidence:
                                results["first_document"].update(evidence)

                        if args.first_check == "responsive":
                            evidence = stage(
                                "first_responsive", check_responsive, page, args.fixture_url,
                                args.output_dir, timeout_ms,
                            )
                            if evidence:
                                results["first_responsive"].update(evidence)
                                stage("cdp_page", interact_cdp, page, args.output_dir)
                            else:
                                results["cdp_page"] = {"status": "blocked"}
                        else:
                            stage("cdp_page", check_cdp, page, args.fixture_url, args.output_dir,
                                  record_viewport if args.first_check == "document" else None)
                        if results["cdp_page"]["status"] == "passed":
                            evidence = stage(
                                "novnc_input", check_novnc,
                                playwright, page, viewer_url, args.output_dir, timeout_ms,
                            )
                            if evidence:
                                results["novnc_input"].update(evidence)
                    finally:
                        stage("cdp_page_close", page.close)
                stage("cdp_disconnect", browser.close)
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url", required=True, help="guest browser demo HTTP origin")
    parser.add_argument("--fixture-url", required=True, help="fixture.html URL reachable from the guest")
    parser.add_argument("--output-dir", required=True, type=Path, help="new directory for results and PNGs")
    parser.add_argument("--first-check", choices=("blank", "document", "responsive"),
                        help="check the first tab before interaction; run each case in a fresh guest")
    parser.add_argument("--timeout", default=20, type=int, help="discovery and browser action timeout in seconds")
    args = parser.parse_args()
    if args.timeout <= 0:
        parser.error("--timeout must be positive")
    args.output_dir.mkdir(parents=True, exist_ok=False)
    results = run(args)
    report = json.dumps(results, indent=2) + "\n"
    (args.output_dir / "result.json").write_text(report, encoding="utf-8")
    print(report, end="")
    return 0 if all(result["status"] == "passed" for result in results.values()) else 1


if __name__ == "__main__":
    raise SystemExit(main())
