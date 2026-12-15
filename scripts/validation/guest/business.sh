export GOMAXPROCS=2
$B check server >/tmp/server 2>&1 &
server=$!
sleep 1
mode=$seed
if [ "$profile" = proxy ]; then mode=loss5; fi
case $mode in
clean) opt="delay 5ms";;
jitter) opt="delay 15ms 7ms reorder 15% 30%";;
loss5) opt="delay 5ms loss 5%";;
loss10) opt="delay 5ms loss 10%";;
burst) opt="delay 5ms loss gemodel 1.31579% 25% 100% 0%";;
stress) opt="delay 15ms 7ms loss 10% reorder 15% 30%";;
*) echo BAD_MODE; poweroff -f; exit 1;;
esac
tc qdisc add dev eth0 root netem $opt seed "$left"
$B tc qdisc add dev eth1 root netem $opt seed "$right"
if [ "$profile" = proxy ]; then
    check bulk
else
for task in small bulk mix; do
echo START $task
timeout 95 check $task || { echo FAILURE $task; cat /tmp/server; exit 1; }
done
for mode in video desktop; do
$B timeout 10 frames r $mode &
r=$!
sleep 0.25
frames s $mode
wait $r
done
fi
tc -s qdisc show dev eth0
$B tc -s qdisc show dev eth1
tc qdisc del dev eth0 root
$B tc qdisc del dev eth1 root
for p in "" "$B"; do
$p easytier-cli stats prometheus | grep -E '^tcp_proxy_connect|^udp_fec_(packets_recovered|source_packets_rx|repair_packets_rx)' || true
done
cat /tmp/server
kill "$server"
wait "$server" || true
