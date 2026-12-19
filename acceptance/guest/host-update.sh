for _ in $(seq 1 30); do
    test "$(cat /work/host-update)" = LIVE_UPDATE && exit 0
    sleep 0.1
done
exit 1
