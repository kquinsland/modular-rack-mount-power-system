#!/usr/bin/env bash
# Run from the repository root under mise, with only these adapters on the CAN pair.
set -euo pipefail

interfaces=()
for serial in 206B3499454650152 20703370574350142; do
    matches=()
    for net in /sys/class/net/can*; do
        if [[ -r "$net/device/../serial" && $(<"$net/device/../serial") == "$serial" ]]; then
            matches+=("${net##*/}")
        fi
    done
    if (( ${#matches[@]} != 1 )); then
        echo "Expected one RH02 interface for USB serial $serial" >&2
        exit 1
    fi
    interfaces+=("${matches[0]}")
done
configure() {
    local device
    for device in "${interfaces[@]}"; do sudo ip link set dev "$device" down; done
    for device in "${interfaces[@]}"; do
        sudo ip link set dev "$device" up type can bitrate 500000 dbitrate "$1" fd on
    done
}
sudo -v
trap 'configure 2000000' EXIT
best=0
for rate in 2000000 4000000 5000000; do
    configure "$rate"
    if uv run scripts/check_can_goodput.py pair "${interfaces[@]}" --data-rate "$rate"; then
        best=$rate
    else
        echo "Short run failed at $rate; see capture for evidence." >&2
        break
    fi
done
if (( best == 0 )); then exit 1; fi
configure "$best"
uv run scripts/check_can_goodput.py pair "${interfaces[@]}" --data-rate "$best" --count 100000
(( best == 5000000 ))
