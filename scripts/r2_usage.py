#!/usr/bin/env python3
"""R2全バケットのオブジェクト数・合計バイトをprefix別に集計する（読み取り専用）。"""
import collections, json, os, sys, urllib.parse, urllib.request, urllib.error
API="https://api.cloudflare.com/client/v4"
token=os.environ["CLOUDFLARE_API_TOKEN"]
def req(path):
    r=urllib.request.Request(API+path,headers={"Authorization":f"Bearer {token}"})
    with urllib.request.urlopen(r,timeout=120) as resp:
        return json.loads(resp.read())
acct=os.environ.get("CLOUDFLARE_ACCOUNT_ID","").strip()
if not acct:
    accts=req("/accounts?per_page=50").get("result") or []
    assert len(accts)==1, f"accounts={len(accts)}"
    acct=accts[0]["id"]; print(f"::add-mask::{acct}")
buckets=req(f"/accounts/{acct}/r2/buckets").get("result") or {}
buckets=buckets.get("buckets",[]) if isinstance(buckets,dict) else buckets
grand_c=grand_b=0
for b in buckets:
    name=b["name"]; cursor=None; cnt=0; total=0; pref=collections.Counter(); prefc=collections.Counter()
    while True:
        q={"per_page":"1000"}
        if cursor: q["cursor"]=cursor
        body=req(f"/accounts/{acct}/r2/buckets/{name}/objects?"+urllib.parse.urlencode(q))
        result=body.get("result") or []
        objs=result.get("objects",[]) if isinstance(result,dict) else result
        for o in objs:
            cnt+=1; total+=o.get("size",0)
            parts=o.get("key","").split("/")
            p="/".join(parts[:2])+"/" if len(parts)>1 else o.get("key","")
            pref[p]+=o.get("size",0); prefc[p]+=1
        cursor=(body.get("result_info") or {}).get("cursor")
        if not cursor or not objs: break
    print(f"bucket {name}: objects={cnt} bytes={total} ({total/1e9:.3f} GB)")
    for p in sorted(pref): print(f"  {p} objects={prefc[p]} bytes={pref[p]} ({pref[p]/1e9:.3f} GB)")
    grand_c+=cnt; grand_b+=total
print(f"TOTAL objects={grand_c} bytes={grand_b} ({grand_b/1e9:.3f} GB / free 10 GB)")
