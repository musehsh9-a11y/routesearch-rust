#!/usr/bin/env python3
"""事前計算シャードを Cloudflare R2 へアップロードする。

GitHub Actions 上で実行する想定。認証は環境変数 CLOUDFLARE_API_TOKEN
（Workers R2 Storage Edit 権限）。CLOUDFLARE_ACCOUNT_ID が無ければ
/accounts 一覧から引く（1件のときだけ）。

キー形式は routesearch 側 api/src/shard.ts の metaKey / shardKey と同一:
  precompute/<dataVersion>/meta.bin
  precompute/<dataVersion>/shard/<originIndex>.bin

usage:
  upload_r2.py ensure-bucket --bucket routesearch-fares
  upload_r2.py upload --dir out --worker 0 --data-version 2026-12-16.58 \
      --bucket routesearch-fares
  upload_r2.py verify --data-version 2026-12-16.58 --bucket routesearch-fares \
      --expected-count 2650 --expected-bytes 4604963874
"""

import argparse
import concurrent.futures
import glob
import json
import os
import random
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

API = "https://api.cloudflare.com/client/v4"


def api_request(method, path, token, data=None, content_type=None, raw=False):
    url = API + path
    headers = {"Authorization": f"Bearer {token}"}
    if content_type:
        headers["Content-Type"] = content_type
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=300) as resp:
            body = resp.read()
            return resp.status, (body if raw else json.loads(body or b"{}"))
    except urllib.error.HTTPError as e:
        body = e.read()
        try:
            parsed = json.loads(body or b"{}")
        except json.JSONDecodeError:
            parsed = {"success": False, "errors": [{"message": body[:500].decode("utf-8", "replace")}]}
        return e.code, parsed


def resolve_account_id(token):
    account_id = os.environ.get("CLOUDFLARE_ACCOUNT_ID", "").strip()
    if account_id:
        return account_id
    status, body = api_request("GET", "/accounts?per_page=50", token)
    accounts = body.get("result") or []
    if status != 200 or not body.get("success") or not accounts:
        print(
            "ERROR: CLOUDFLARE_ACCOUNT_ID が無く、トークンからもアカウント一覧を"
            f"引けなかった (status={status}, errors={body.get('errors')})。"
            "リポジトリSecretに CLOUDFLARE_ACCOUNT_ID を追加してください。",
            file=sys.stderr,
        )
        sys.exit(3)
    if len(accounts) != 1:
        names = [a.get("name") for a in accounts]
        print(
            f"ERROR: アカウントが{len(accounts)}件あるため特定できない: {names}。"
            "CLOUDFLARE_ACCOUNT_ID をSecretに追加してください。",
            file=sys.stderr,
        )
        sys.exit(3)
    account_id = accounts[0]["id"]
    # 以降のログでマスクさせる
    print(f"::add-mask::{account_id}")
    print(f"account resolved from token: {accounts[0].get('name')}")
    return account_id


def ensure_bucket(token, account_id, bucket):
    # 切り分け用: 一覧が引けるか（R2有効化・権限の確認）
    ls, lb = api_request("GET", f"/accounts/{account_id}/r2/buckets", token)
    if ls == 200 and lb.get("success"):
        result = lb.get("result") or {}
        buckets = result.get("buckets", []) if isinstance(result, dict) else result
        print(f"r2 buckets list ok: {[b.get('name') for b in buckets]}")
    else:
        print(f"r2 buckets list failed: status={ls} errors={lb.get('errors')}")
    status, body = api_request(
        "GET", f"/accounts/{account_id}/r2/buckets/{bucket}", token
    )
    if status == 200 and body.get("success"):
        print(f"bucket exists: {bucket}")
        return
    print(f"bucket not found (status={status}), creating: {bucket}")
    status, body = api_request(
        "POST",
        f"/accounts/{account_id}/r2/buckets",
        token,
        data=json.dumps({"name": bucket}).encode(),
        content_type="application/json",
    )
    if status not in (200, 201) or not body.get("success"):
        print(
            f"ERROR: バケット作成失敗 status={status} errors={body.get('errors')}。"
            "R2自体が有効化されていない可能性がある。",
            file=sys.stderr,
        )
        sys.exit(1)
    print(f"bucket created: {bucket}")


def put_object(token, account_id, bucket, key, path):
    with open(path, "rb") as f:
        data = f.read()
    quoted = urllib.parse.quote(key, safe="/")
    last = None
    # Cloudflare APIのレート制限(429)に当たるため、長めの指数バックオフで粘る。
    # 20ジョブ並列×スレッド並列だと一斉に429になるのでジッタでばらす。
    for attempt in range(15):
        try:
            status, body = api_request(
                "PUT",
                f"/accounts/{account_id}/r2/buckets/{bucket}/objects/{quoted}",
                token,
                data=data,
                content_type="application/octet-stream",
            )
        except (urllib.error.URLError, TimeoutError, ConnectionError) as e:
            status, body = 0, {"errors": [str(e)]}
        if status in (200, 201) and body.get("success"):
            return key, len(data)
        last = (status, body.get("errors"))
        if status not in (0, 429) and status < 500:
            break
        time.sleep(min(90, 5 * (2**attempt)) + random.uniform(0, 10))
    raise RuntimeError(f"PUT failed {key}: status={last[0]} errors={last[1]}")


def cmd_upload(args, token, account_id):
    rows = []
    for mf in sorted(glob.glob(os.path.join(args.dir, "manifest-*.jsonl"))):
        with open(mf) as f:
            for line in f:
                line = line.strip()
                if line:
                    rows.append(json.loads(line))
    if not rows:
        print(f"ERROR: manifestが無い: {args.dir}", file=sys.stderr)
        sys.exit(2)
    jobs = []
    for r in rows:
        if r["dataVersion"] != args.data_version:
            print(
                f"ERROR: dataVersion不一致 {r['dataVersion']} != {args.data_version}",
                file=sys.stderr,
            )
            sys.exit(2)
        path = os.path.join(args.dir, r["file"])
        size = os.path.getsize(path)
        if size != r["bytes"]:
            print(
                f"ERROR: サイズ不一致 {r['file']} {size} != manifest {r['bytes']}",
                file=sys.stderr,
            )
            sys.exit(2)
        key = f"precompute/{args.data_version}/shard/{r['originIndex']}.bin"
        jobs.append((key, path))
    if args.worker == 0:
        meta = os.path.join(args.dir, "meta.bin")
        if not os.path.exists(meta):
            print("ERROR: meta.binが無い", file=sys.stderr)
            sys.exit(2)
        jobs.append((f"precompute/{args.data_version}/meta.bin", meta))
    total = sum(os.path.getsize(p) for _, p in jobs)
    print(f"worker {args.worker}: uploading {len(jobs)} objects, {total} bytes")
    done = 0
    done_bytes = 0
    # 20ジョブ並列で走るため、ジョブ内は2並列まで（429回避）
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as ex:
        futures = [
            ex.submit(put_object, token, account_id, args.bucket, key, path)
            for key, path in jobs
        ]
        for fut in concurrent.futures.as_completed(futures):
            key, n = fut.result()  # 失敗は例外で全体を落とす
            done += 1
            done_bytes += n
            if done % 25 == 0 or done == len(jobs):
                print(f"  {done}/{len(jobs)} ({done_bytes}/{total} bytes)")
    print(f"worker {args.worker}: uploaded {done} objects, {done_bytes} bytes")


def cmd_verify(args, token, account_id):
    prefix = f"precompute/{args.data_version}/"
    cursor = None
    count = 0
    total = 0
    keys = set()
    while True:
        q = {"prefix": prefix, "per_page": "1000"}
        if cursor:
            q["cursor"] = cursor
        path = (
            f"/accounts/{account_id}/r2/buckets/{args.bucket}/objects?"
            + urllib.parse.urlencode(q)
        )
        status, body = api_request("GET", path, token)
        if status != 200 or not body.get("success"):
            print(
                f"ERROR: 一覧取得失敗 status={status} errors={body.get('errors')}",
                file=sys.stderr,
            )
            sys.exit(1)
        result = body.get("result") or []
        objects = result.get("objects", []) if isinstance(result, dict) else result
        for o in objects:
            count += 1
            total += o.get("size", 0)
            keys.add(o.get("key"))
        info = body.get("result_info") or {}
        cursor = info.get("cursor")
        if not cursor or not objects:
            break
    print(f"verify: prefix={prefix} objects={count} bytes={total}")
    meta_key = f"precompute/{args.data_version}/meta.bin"
    if meta_key not in keys:
        print(f"ERROR: {meta_key} が無い", file=sys.stderr)
        sys.exit(1)
    missing = [
        i
        for i in range(2649)
        if f"precompute/{args.data_version}/shard/{i}.bin" not in keys
    ]
    if missing:
        print(f"ERROR: 欠落シャード {len(missing)}件 例: {missing[:10]}", file=sys.stderr)
        sys.exit(1)
    if args.expected_count is not None and count != args.expected_count:
        print(
            f"ERROR: 件数不一致 {count} != expected {args.expected_count}",
            file=sys.stderr,
        )
        sys.exit(1)
    if args.expected_bytes is not None and total != args.expected_bytes:
        print(
            f"ERROR: バイト数不一致 {total} != expected {args.expected_bytes}",
            file=sys.stderr,
        )
        sys.exit(1)
    print("verify: OK (meta + shard 0..2648 全件あり)")


def cmd_delete_prefix(args, token, account_id):
    prefix = f"precompute/{args.data_version}/"
    keys = []
    cursor = None
    while True:
        q = {"prefix": prefix, "per_page": "1000"}
        if cursor:
            q["cursor"] = cursor
        path = (
            f"/accounts/{account_id}/r2/buckets/{args.bucket}/objects?"
            + urllib.parse.urlencode(q)
        )
        status, body = api_request("GET", path, token)
        if status != 200 or not body.get("success"):
            print(f"ERROR: 一覧取得失敗 status={status} errors={body.get('errors')}", file=sys.stderr)
            sys.exit(1)
        result = body.get("result") or []
        objects = result.get("objects", []) if isinstance(result, dict) else result
        keys.extend(o.get("key") for o in objects)
        info = body.get("result_info") or {}
        cursor = info.get("cursor")
        if not cursor or not objects:
            break
    print(f"delete-prefix: prefix={prefix} objects={len(keys)}")
    def delete_one(key):
        quoted = urllib.parse.quote(key, safe="/")
        for attempt in range(15):
            try:
                status, body = api_request(
                    "DELETE",
                    f"/accounts/{account_id}/r2/buckets/{args.bucket}/objects/{quoted}",
                    token,
                )
            except (urllib.error.URLError, TimeoutError, ConnectionError) as e:
                status, body = 0, {"errors": [str(e)]}
            if status in (200, 204) and (status == 204 or body.get("success")):
                return key
            if status not in (0, 429) and status < 500:
                raise RuntimeError(f"DELETE failed {key}: status={status} errors={body.get('errors')}")
            time.sleep(min(90, 5 * (2**attempt)) + random.uniform(0, 10))
        raise RuntimeError(f"DELETE failed {key}: retries exhausted")
    done = 0
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
        for _ in ex.map(delete_one, keys):
            done += 1
            if done % 500 == 0 or done == len(keys):
                print(f"  deleted {done}/{len(keys)}")
    print(f"delete-prefix: done {done} objects")


def main():
    p = argparse.ArgumentParser()
    sub = p.add_subparsers(dest="cmd", required=True)
    for name in ("ensure-bucket", "upload", "verify", "delete-prefix"):
        sp = sub.add_parser(name)
        sp.add_argument("--bucket", default="routesearch-fares")
        if name in ("upload", "verify", "delete-prefix"):
            sp.add_argument("--data-version", required=True)
        if name == "upload":
            sp.add_argument("--dir", required=True)
            sp.add_argument("--worker", type=int, required=True)
        if name == "verify":
            sp.add_argument("--expected-count", type=int)
            sp.add_argument("--expected-bytes", type=int)
    args = p.parse_args()
    token = os.environ.get("CLOUDFLARE_API_TOKEN", "").strip()
    if not token:
        print("ERROR: CLOUDFLARE_API_TOKEN が無い", file=sys.stderr)
        sys.exit(3)
    account_id = resolve_account_id(token)
    if args.cmd == "ensure-bucket":
        ensure_bucket(token, account_id, args.bucket)
    elif args.cmd == "upload":
        cmd_upload(args, token, account_id)
    elif args.cmd == "verify":
        cmd_verify(args, token, account_id)
    elif args.cmd == "delete-prefix":
        cmd_delete_prefix(args, token, account_id)


if __name__ == "__main__":
    main()
