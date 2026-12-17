#!/usr/bin/env python3
"""Temporary FIX77 deploy helper: binding-only updates via Cloudflare API.

Modes: deploy (KV bulk put + DATA_VERSION), ratelimit, rollback.
Worker code is unchanged between data .58 and .59, so only settings
bindings and KV meta data need updating.
"""
import json
import os
import subprocess
import sys
import time
import urllib.error
import urllib.request
import uuid

API = "https://api.cloudflare.com/client/v4"
TOKEN = os.environ["CLOUDFLARE_API_TOKEN"]
ACCOUNT = os.environ["CLOUDFLARE_ACCOUNT_ID"]
DATA_VERSION = "2026-12-17.59"
OLD_VERSION = "2026-12-16.58"


def req(method, path, data=None, content_type=None):
    headers = {"Authorization": f"Bearer {TOKEN}"}
    if content_type:
        headers["Content-Type"] = content_type
    r = urllib.request.Request(API + path, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(r, timeout=120) as resp:
            return resp.status, json.loads(resp.read() or b"{}")
    except urllib.error.HTTPError as e:
        body = e.read()
        try:
            return e.code, json.loads(body or b"{}")
        except json.JSONDecodeError:
            return e.code, {"success": False, "errors": [{"message": body[:500].decode("utf-8", "replace")}]}


def get_settings(script):
    status, body = req("GET", f"/accounts/{ACCOUNT}/workers/scripts/{script}/settings")
    if status != 200 or not body.get("success"):
        print(f"ERROR get settings {script}: {status} {body.get('errors')}")
        sys.exit(1)
    return body["result"]


KEEP = {
    "plain_text": ["name", "type", "text"],
    "secret_text": ["name", "type"],
    "kv_namespace": ["name", "type", "namespace_id"],
    "r2_bucket": ["name", "type", "bucket_name"],
    "service": ["name", "type", "service", "environment"],
    "ratelimit": ["name", "type", "namespace_id", "simple"],
    "d1": ["name", "type", "id"],
    "queue": ["name", "type", "queue_name"],
    "analytics_engine": ["name", "type", "dataset"],
    "hyperdrive": ["name", "type", "id"],
    "vectorize": ["name", "type", "index_name"],
    "ai": ["name", "type"],
    "browser": ["name", "type"],
    "mtls_certificate": ["name", "type", "certificate_id"],
    "dispatch_namespace": ["name", "type", "namespace", "outbound"],
    "wasm_module": ["name", "type", "part"],
    "text_blob": ["name", "type", "part"],
    "data_blob": ["name", "type", "part"],
    "json": ["name", "type", "json"],
}


def clean_bindings(bindings):
    out = []
    for b in bindings:
        keys = KEEP.get(b.get("type"))
        if keys is None:
            print(f"ERROR unknown binding type: {b.get('type')} name={b.get('name')}")
            sys.exit(1)
        out.append({k: b[k] for k in keys if k in b and b[k] is not None})
    return out


def patch_settings(script, settings, bindings):
    payload = {"bindings": bindings}
    for k in ("compatibility_date", "compatibility_flags", "usage_model", "limits", "tail_consumers", "placement", "logpush", "observability"):
        if settings.get(k) is not None:
            payload[k] = settings[k]
    boundary = uuid.uuid4().hex
    body = (
        f"--{boundary}\r\n"
        'Content-Disposition: form-data; name="settings"\r\n'
        "Content-Type: application/json\r\n\r\n"
        + json.dumps(payload)
        + f"\r\n--{boundary}--\r\n"
    ).encode()
    status, resp = req(
        "PATCH",
        f"/accounts/{ACCOUNT}/workers/scripts/{script}/settings",
        data=body,
        content_type=f"multipart/form-data; boundary={boundary}",
    )
    if status != 200 or not resp.get("success"):
        print(f"ERROR patch settings {script}: {status} {resp.get('errors')}")
        sys.exit(1)
    print(f"patched {script} bindings: {[(b['name'], b['type']) for b in bindings]}")


def show_bindings(script, settings):
    for b in settings.get("bindings", []):
        extra = b.get("text", "") if b.get("type") == "plain_text" else ""
        print(f"  {script}: {b.get('name')} ({b.get('type')}) {extra}")


def kv_bulk_put():
    # resolve namespace id by title
    status, body = req("GET", f"/accounts/{ACCOUNT}/storage/kv/namespaces?per_page=100")
    if status != 200 or not body.get("success"):
        print(f"ERROR kv list: {status} {body.get('errors')}")
        sys.exit(1)
    ns = next((n for n in body["result"] if n["title"] == "FARES" or n["title"].endswith("-FARES")), None)
    if not ns:
        print("ERROR FARES namespace not found")
        sys.exit(1)
    with open("/tmp/kv_meta.json", "rb") as f:
        data = f.read()
    items = json.loads(data)
    print(f"KV bulk put {len(items)} keys: {[i['key'] for i in items]}")
    status, body = req(
        "PUT",
        f"/accounts/{ACCOUNT}/storage/kv/namespaces/{ns['id']}/bulk",
        data=data,
        content_type="application/json",
    )
    if status != 200 or not body.get("success"):
        print(f"ERROR kv bulk: {status} {body.get('errors')}")
        sys.exit(1)
    print("KV bulk put ok")


def set_data_version(version):
    settings = get_settings("routesearch-api")
    show_bindings("routesearch-api(before)", settings)
    bindings = clean_bindings(settings.get("bindings", []))
    found = False
    for b in bindings:
        if b["name"] == "DATA_VERSION" and b["type"] == "plain_text":
            b["text"] = version
            found = True
    if not found:
        bindings.append({"name": "DATA_VERSION", "type": "plain_text", "text": version})
    patch_settings("routesearch-api", settings, bindings)


def health():
    for i in range(12):
        try:
            with urllib.request.urlopen("https://routesearch-gateway.musehsh9.workers.dev/v1/health", timeout=15) as r:
                print("health:", r.status, r.read().decode())
                return
        except Exception as e:
            print(f"health retry {i}: {e}")
            time.sleep(5)


def main():
    mode = sys.argv[1]
    if mode == "deploy":
        kv_bulk_put()
        set_data_version(DATA_VERSION)
    elif mode == "rollback":
        set_data_version(OLD_VERSION)
    elif mode == "ratelimit":
        settings = get_settings("routesearch-gateway")
        show_bindings("routesearch-gateway(before)", settings)
        bindings = clean_bindings(settings.get("bindings", []))
        if any(b["name"] == "RATE_LIMITER" for b in bindings):
            print("RATE_LIMITER already present")
        else:
            bindings.append({
                "name": "RATE_LIMITER",
                "type": "ratelimit",
                "namespace_id": "1001",
                "simple": {"limit": 60, "period": 60},
            })
            patch_settings("routesearch-gateway", settings, bindings)
    else:
        print(f"unknown mode {mode}")
        sys.exit(2)
    health()


if __name__ == "__main__":
    main()
