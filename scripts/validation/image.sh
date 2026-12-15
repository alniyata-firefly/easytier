#!/usr/bin/env bash
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$1
kernel=$2
core=$3
cli=$4
mkdir -p "$root"/{bin,dev,sys,proc,run,tmp,etc,lib/modules,var}
ln -s /run "$root/var/run"
echo '127.0.0.1 localhost' >"$root/etc/hosts"
copy_bin() {
    local bin=$1
    cp -L "$bin" "$root/bin/$2"
    local deps
    deps=$(ldd "$bin" 2>&1 || true)
    if grep -q 'not found' <<<"$deps"; then echo "$deps"; exit 1; fi
    while read -r lib; do
        cp -L --parents "$lib" "$root/"
    done < <(awk '$2=="=>" && $3~/^\//{print $3} $1~/^\//{print $1}' <<<"$deps")
}
for name in busybox ip tc ping; do copy_bin "$(command -v "$name")" "$name"; done
for app in sh mount mkdir insmod mknod cat sed sleep timeout grep poweroff; do
    ln -s busybox "$root/bin/$app"
done
copy_bin "$core" easytier-core
copy_bin "$cli" easytier-cli
cp "$here"/guest/* "$root/"
chmod +x "$root/init"
touch "$root/load-modules"
for mod in tun sch_netem veth; do
    modprobe -S "$kernel" --show-depends "$mod" >"$root/deps"
    while read -r op path rest; do
        [[ $op == insmod ]] || continue
        dst=/lib/modules/$(basename "$path" | sed 's/\.ko.*/.ko/')
        [[ -f $root$dst ]] && continue
        case "$path" in
            *.xz) xz -dc "$path" ;;
            *.zst) zstd -dc "$path" ;;
            *.gz) gzip -dc "$path" ;;
            *.ko) cat "$path" ;;
            *) exit 1 ;;
        esac >"$root$dst"
        echo "insmod $dst" >>"$root/load-modules"
    done <"$root/deps"
done
cd "$here/workload"
CGO_ENABLED=0 go build -mod=readonly -buildvcs=false -o "$root/bin/check" .
for tool in frames traffic; do
    gcc -O2 -fno-strict-aliasing "$tool.c" -o "$root/bin/$tool"
done
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout "$root/key" -out "$root/cert" -days 2 -nodes -subj '/CN=isolated.test' -addext 'subjectAltName=IP:10.77.0.2,IP:fd77::2'
cd "$root"
find . | cpio -o -H newc --quiet >../vm.img
