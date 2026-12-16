"""Validate complete runs, retain raw metrics and compare against a pinned baseline."""
import csv
import json
import re
import sys
from pathlib import Path
from statistics import mean
from run import HERE, plans

BASE = HERE / "baseline"
NAMES = dict(clean="无丢包", loss5="随机 5%", loss10="随机 10%", burst="突发 5%",
             jitter="抖动乱序", stress="乱序和 10% 丢包")
MODELS = dict(clean="delay 5ms", loss5="loss 5%", loss10="loss 10%",
              burst="loss gemodel", jitter="reorder 15%", stress="loss 10% reorder 15%")
FIELDS = dict(SMALL=6, BULK=4, FRAME=7)


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def business(text, profile, mode, algo="Zstd"):
    proxy = profile == "proxy"
    halves = text.split("extra=" if proxy else f"CASE {algo} ")[1:]
    flags = ["true", "false"] if profile == "forward" else ["false", "true"]
    require([p.splitlines()[0] for p in halves] == flags, "missing or reversed flags")
    for flag, block in zip(flags, halves):
        model = "loss5" if proxy else mode
        q = re.findall(r"^qdisc netem .*", block, re.M)
        require(len(q) == 2 and all(MODELS[model] in line for line in q), "wrong netem")
        if model in ("clean", "jitter"):
            require(not any("loss" in line for line in q), "unexpected loss")
        repairs = re.findall(r'^udp_fec_repair_packets_rx.*? (\d+)', block, re.M)
        require(len(repairs) == 2 and all((int(n)>0) == (proxy or flag=="true") for n in repairs),
                "FEC state disagrees with configuration")
        if proxy:
            require(f"CASE {algo} true" in block, "proxy case missing base FEC marker")
            require(re.search(r'^tcp_proxy_connect\{.*protocol="'+mode.upper()+r'".*\} [1-9]', block, re.M),
                    "proxy path not confirmed")
        expected = {(load, "BULK", name) for load in (["solo"] if proxy else ["solo","mix"])
                    for name in ("tcp","https","kcp","h3")}
        if not proxy:
            expected.update((load,"SMALL",name) for load in ("solo","mix") for name in ("game","dns"))
            expected.update(("solo","FRAME",name) for name in ("video","desktop"))
        for kind, raw in re.findall(r'^(SMALL|BULK|FRAME) (.*)', block, re.M):
            args = raw.split()
            if kind == "FRAME":
                args.insert(0,"solo")
            load, name, *v = args
            expected.remove((load,kind,name))
            require(len(v)==FIELDS[kind], raw)
            if kind=="BULK":
                require(v[-1]=="<nil>" and float(v[1])>0,raw)
            elif kind=="SMALL":
                n,ok,late=map(int,v[:3])
                require(n==(300 if name=="game" else 600) and 0<ok<=n and 0<=late<=ok,raw)
                require(mode!="clean" or ok==n,raw)
            else:
                n,received,frames,full,fast,good,end=map(int,v)
                require(n==(1020 if name=="video" else 486) and 0<received<=n
                        and 0<=fast<=good<=end<=full<=frames==180,raw)
                require(mode!="clean" or full==180,raw)
            yield [int(profile=="reverse"),mode,flag,kind,load,name,*v]
        require(not expected, f"missing {expected}")


def loss(text,profile,seed):
    modes=("1 3 5 8 10" if profile=="long" else
           "0 1 3 5 6 7 8 9 10 12 15 18 20 25 30 40 50 b2 b4 b8 b10x4 b2x4").split()
    parts=text.split("TEST ")
    require([x.splitlines()[0] for x in parts[1:]]==modes,"missing loss scenarios")
    def recovered(part):
        return int(re.search(r'udp_fec_packets_recovered.*? (\d+)',part)[1])
    prev=recovered(parts[0])
    for mode,part in zip(modes,parts[1:]):
        n,ok,bad,dup=map(int,re.search(r'CHECK udp total=(\d+) ok=(\d+) bad=(\d+) dup=(\d+)',part).groups())
        sent,dropped=map(int,re.search(r'bytes (\d+) pkt \(dropped (\d+)',part).groups())
        speed=float(re.search(r'Mbps=(\S+)',part)[1])
        now=recovered(part)
        require(n==(10000 if profile=="long" else 1500) and 0 < ok <= n and speed > 0 and not bad and not dup and prev<=now,part)
        require("backlog 0b 0p" in part and ("seed "+seed) in part and sent>0,mode)
        if mode=="0":
            require(ok==n and dropped==0,mode)
        else:
            require(dropped>0 and ("loss gemodel" if mode.startswith("b") else f"loss {mode}%") in part,mode)
        yield [seed,mode,sent+dropped,dropped,n,n-ok,now-prev,bad,dup,speed]
        prev=now


def parse(folder,profile,mode,algo="Zstd"):
    text=(folder/profile/(mode+".log")).read_text(errors="replace")
    require("SEED "+mode+"\n" in text and text.count("FINISHED")==1 and
            not re.search("FAILURE|panic|BAD_MODE",text,re.I),f"incomplete {profile}/{mode}")
    require(text.count(f"CASE {algo} ")==(1 if profile in ("long","loss") else 2),"codec mismatch")
    if profile in ("long","loss"):
        return list(loss(text,profile,mode))
    return list(business(text,profile,mode,algo))


def metrics(rows):
    result={}
    for _,mode,flag,kind,load,name,*v in rows:
        if kind=="BULK":
            values={"Mbps":float(v[1])}
            if name=="tcp":
                values["retrans"]=int(v[2])
        elif kind=="SMALL":
            values={"on_time_pct":100*(int(v[1])-int(v[2]))/int(v[0]),"p95_ms":float(v[4])}
        else:
            values={"complete_pct":100*int(v[3])/int(v[2]),"50ms_pct":100*int(v[5])/int(v[2])}
        for key,value in values.items():
            result.setdefault((mode,flag,load,name,key),[]).append(value)
    return {key:mean(v) for key,v in result.items()}


def main(folder):
    meta=json.loads((folder/"run.json").read_text())
    tables={"business":[],"loss":[],"proxy":[]}
    for profile,mode in plans[meta["plan"]]:
        table="loss" if profile in ("loss","long") else "proxy" if profile=="proxy" else "business"
        try:
            tables[table].extend(parse(folder,profile,mode,meta.get("compression","Zstd")))
        except Exception as exc:
            raise RuntimeError(f"{profile}/{mode}: {exc}") from exc
    lines=["# EasyTier 回归结果","",meta["core"]["version"],"",f'计划 {meta["plan"]}，压缩 {meta.get("compression","Zstd")}，内核 {meta["kernel"]}，并行数 {meta["jobs"]}。功能检查通过。比较基准始终为 9d978ac8 Zstd，其他算法差值只作横向参考。']
    for table,rows in tables.items():
        if not rows:
            continue
        ref="loss" if table=="loss" else "business"
        with (BASE/f"9d978ac8-{ref}.csv").open() as f:
            header,*baseline=csv.reader(f)
        if table=="proxy":
            header[2]="extra_fec"
        with (folder/(table+".csv")).open("w",newline="") as f:
            csv.writer(f).writerows([header,*rows])
        if table=="proxy":
            lines.append("\nKCP 和 QUIC 代理计数已核实，额外纠错开关各完成四次传输。")
        elif table=="loss":
            lines+=["","|损伤|业务丢失/发送|丢包率|恢复数|相对基线百分点|","|---|---|---|---|---|"]
            def stats(data):
                sums=[sum(int(x[k]) for x in data if x[1]==mode) for k in (4,5,6)]
                return *sums,100*sums[1]/sums[0]
            for mode in dict.fromkeys(r[1] for r in rows):
                n,d,r,p=stats(rows)
                lines.append(f"|{mode}|{d}/{n}|{p:.3f}%|{r}|{p-stats(baseline)[3]:+.3f}|")
        else:
            cur,old=metrics(rows),metrics(baseline)
            lines+=["","|场景|FEC|负载|业务|指标|当前|基线 9d978ac8|差值|","|---|---|---|---|---|---|---|---|"]
            for key,v in sorted(cur.items()):
                m,flag,load,name,metric=key
                lines.append(f"|{NAMES[m]}|{flag}|{load}|{name}|{metric}|{v:.2f}|{old[key]:.2f}|{v-old[key]:+.2f}|")
    (folder/"RESULTS.md").write_text("\n".join(lines)+"\n")
    print(folder/"RESULTS.md")


if __name__=="__main__":
    main(Path(sys.argv[1]))
