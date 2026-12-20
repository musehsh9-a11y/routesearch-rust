#!/usr/bin/env python3
"""R2の指定prefixを全削除する（旧シャード削除用、臨時）。"""
import json, os, sys, time, random, urllib.parse, urllib.request, urllib.error, concurrent.futures
API="https://api.cloudflare.com/client/v4"
token=os.environ["CLOUDFLARE_API_TOKEN"]
prefix=sys.argv[1]
assert prefix.startswith("precompute/") and prefix.endswith("/") and ".." not in prefix, prefix
def req(method,path):
    r=urllib.request.Request(API+path,headers={"Authorization":f"Bearer {token}"},method=method)
    try:
        with urllib.request.urlopen(r,timeout=120) as resp:
            return resp.status,json.loads(resp.read() or b"{}")
    except urllib.error.HTTPError as e:
        try: return e.code,json.loads(e.read() or b"{}")
        except Exception: return e.code,{}
acct=os.environ.get("CLOUDFLARE_ACCOUNT_ID","").strip()
if not acct:
    _,b=req("GET","/accounts?per_page=50"); accts=b.get("result") or []
    assert len(accts)==1; acct=accts[0]["id"]; print(f"::add-mask::{acct}")
bucket="routesearch-fares"
def list_keys():
    keys=[];cursor=None;total=0
    while True:
        q={"prefix":prefix,"per_page":"1000"}
        if cursor: q["cursor"]=cursor
        s,b=req("GET",f"/accounts/{acct}/r2/buckets/{bucket}/objects?"+urllib.parse.urlencode(q))
        assert s==200 and b.get("success"),(s,b.get("errors"))
        result=b.get("result") or []
        objs=result.get("objects",[]) if isinstance(result,dict) else result
        for o in objs: keys.append(o["key"]); total+=o.get("size",0)
        cursor=(b.get("result_info") or {}).get("cursor")
        if not cursor or not objs: break
    return keys,total
keys,total=list_keys()
print(f"delete target prefix={prefix} objects={len(keys)} bytes={total}")
def delete(key):
    quoted=urllib.parse.quote(key,safe="/")
    for attempt in range(15):
        s,b=req("DELETE",f"/accounts/{acct}/r2/buckets/{bucket}/objects/{quoted}")
        if s in (200,201,204) and b.get("success",True): return key
        if s not in (0,429) and s<500: raise RuntimeError(f"DELETE {key} status={s} {b.get('errors')}")
        time.sleep(min(90,5*(2**attempt))+random.uniform(0,10))
    raise RuntimeError(f"DELETE failed {key}")
done=0
with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
    for _ in concurrent.futures.as_completed([ex.submit(delete,k) for k in keys]):
        done+=1
        if done%500==0: print(f"  deleted {done}/{len(keys)}")
keys2,total2=list_keys()
print(f"after delete prefix={prefix} objects={len(keys2)} bytes={total2}")
assert len(keys2)==0
print("delete: OK")
