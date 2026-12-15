stats(){
 $B easytier-cli stats prometheus | grep -E '^udp_fec_(packets_recovered|source_packets_rx|repair_packets_rx)' || true
}
stats
modes="0 1 3 5 6 7 8 9 10 12 15 18 20 25 30 40 50 b2 b4 b8 b10x4 b2x4"
if [ "$profile" = long ]; then export LONG_RUN=1; modes="1 3 5 8 10"; fi
for mode in $modes; do
case "$mode" in
b2) model="gemodel 2.63158% 50% 100% 0%";;
b4) model="gemodel 1.31579% 25% 100% 0%";;
b8) model="gemodel 0.65789% 12.5% 100% 0%";;
b10x4) model="gemodel 2.77778% 25% 100% 0%";;
b2x4) model="gemodel 0.510204% 25% 100% 0%";;
*) model="random $mode%";;
esac
echo TEST $mode
tc qdisc add dev eth0 root netem loss $model seed $seed
$B timeout 75 traffic r udp fd77::2 &
r=$!
sleep 0.25
timeout 70 traffic s udp fd77::2
wait $r
sleep 0.25
tc -s qdisc show dev eth0
tc qdisc del dev eth0 root
stats
done
