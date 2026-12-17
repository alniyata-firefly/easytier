#!/usr/bin/env python3
import argparse, concurrent.futures, hashlib, json, os, subprocess, tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
modes = "clean loss5 loss10 jitter burst stress".split()
jobs = [(r,m) for r in ("forward","reverse") for m in modes]
jobs += [("proxy",p) for p in ("kcp","quic")]
loss = [("loss",s) for s in ("20261215","882714","417521")] + [("long","624310")]
plans = {"smoke":[jobs[0]],"business":jobs,"loss":loss,"full":loss+jobs}

def output(*args):
    return subprocess.check_output(args,cwd=ROOT,text=True).strip()

def main():
    p=argparse.ArgumentParser()
    p.add_argument("plan",choices=plans)
    p.add_argument("--compression",choices=["Zstd","Lzo","Lz4","None"],default="Zstd")
    p.add_argument("--core",type=Path)
    p.add_argument("--cli",type=Path)
    p.add_argument("--out",type=Path,required=True)
    p.add_argument("--kernel",default=os.uname().release)
    p.add_argument("--jobs",type=int,default=2,choices=range(1,7))
    a=p.parse_args()
    if bool(a.core)!=bool(a.cli):p.error("supply both --core and --cli")
    out=a.out.resolve()
    out.mkdir(parents=True,exist_ok=False)
    if not a.core:
        subprocess.run(["cargo","build","--release","--locked","-p","easytier","--bin","easytier-core","--bin","easytier-cli"],cwd=ROOT,check=True)
        target=Path(json.loads(output("cargo","metadata","--locked","--no-deps","--format-version","1"))["target_directory"])/"release"
        a.core,a.cli=target/"easytier-core",target/"easytier-cli"
    kernel=Path("/boot/vmlinuz-"+a.kernel)
    meta=dict(plan=a.plan,compression=a.compression,commit=output("git","rev-parse","HEAD"),dirty=bool(output("git","status","--porcelain")),kernel=a.kernel,jobs=a.jobs,qemu=output("qemu-system-x86_64","--version").splitlines()[0])
    for k,f in (("core",a.core),("cli",a.cli)):
        meta[k]=dict(version=output(str(f.resolve()),"--version"),sha256=hashlib.sha256(f.read_bytes()).hexdigest())
    (out/"run.json").write_text(json.dumps(meta,indent=2))
    with tempfile.TemporaryDirectory() as tmp:
        img=Path(tmp)/"vm.img"
        subprocess.run(["bash",HERE/"image.sh",Path(tmp)/"root",a.kernel,a.core.resolve(),a.cli.resolve()],check=True)
        def run(pair):
            profile,mode=pair
            path=out/profile/(mode+".log")
            path.parent.mkdir(exist_ok=True)
            print(profile,mode,flush=True)
            with path.open("wb") as log:
                subprocess.run(["qemu-system-x86_64","-accel","tcg,thread=multi","-cpu","max","-smp","4","-m","2048","-nic","none","-no-reboot","-nographic","-kernel",kernel,"-initrd",img,"-append",f"console=ttyS0 quiet panic=1 trial={mode} profile={profile} codec={a.compression}"],stdout=log,stderr=subprocess.STDOUT,stdin=subprocess.DEVNULL,timeout=600,check=True)
            if "FINISHED" not in path.read_text(errors="replace"):raise RuntimeError(path)
        with concurrent.futures.ThreadPoolExecutor(a.jobs) as pool:
            list(pool.map(run,plans[a.plan]))
    subprocess.run(["python3",HERE/"report.py",out],check=True)

if __name__=="__main__":main()
