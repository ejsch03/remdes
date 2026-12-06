#!/usr/bin/env bash
# Tests how viewers get to sharers through routers (NATs) and firewalls: straight to the sharer's
# address, or by a port the sharer's router forwards, set up by hand or when the sharer asks. All
# of it happens in network namespaces: it needs no root, and touches nothing outside of them.
#
#     scripts/test-nat.sh              # all cases
#     scripts/test-nat.sh symmetric    # those with this in their description
#
# Needs unprivileged user namespaces, util-linux, iproute2, nftables and Python 3.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
bin=$root/target/release

if [ "${1-}" != --inside ]; then
    for tool in unshare ip tc nft python3; do
        command -v $tool > /dev/null || { echo "error: $tool not found" >&2; exit 1; }
    done
    cargo build --manifest-path "$root/Cargo.toml" --release -p common --examples
    exec unshare --user --map-root-user --net --mount --pid --fork --kill-child --mount-proc \
        bash "${BASH_SOURCE[0]}" --inside "$@"
fi
only=${2-}
export REMDES_PASSWORD=hunter22

# The namespaces' names and the logs are in here.
mount -t tmpfs tmpfs /run
mkdir /run/netns /run/logs

# A stream to replay: a keyframe and 59 other frames, of a kind.
frame() { printf "\\0\\0\\0\\1\\x$1\\1\\x80" && head -c "$2" /dev/zero | tr '\0' '\377'; }
{ frame 26 20000 && for _ in {1..59}; do frame 02 5000; done; } > /run/stream.h265

at() { ip netns exec "$@"; }

# Adds a host or router.
host() {
    ip netns add "$1"
    ip -n "$1" link set lo up
    at "$1" sysctl -qw net.ipv4.ip_forward=1 net.ipv6.conf.all.forwarding=1
}

# Connects two, and gives each an IPv4 and an IPv6 address on that link.
wire() { # from, its interface, its addresses; to, its interface, its addresses
    ip link add "$2" netns "$1" type veth peer name "$6" netns "$5"
    ip -n "$1" addr add "$3" dev "$2"
    ip -n "$1" addr add "$4" dev "$2" nodad
    ip -n "$5" addr add "$7" dev "$6"
    ip -n "$5" addr add "$8" dev "$6" nodad
    ip -n "$1" link set "$2" up
    ip -n "$5" link set "$6" up
}

gateway() { # of whom, over IPv4, over IPv6
    ip -n "$1" route add default via "$2"
    ip -n "$1" route add default via "$3"
}

# What a router does to whatever leaves by its interface `wan`, and lets in there.
router() { # which, kind
    local masquerade=masquerade forward=
    case $2 in
    symmetric) masquerade="masquerade fully-random" ;;
    forwarding) forward='iifname "wan" udp dport 54287 dnat to 192.168.1.5' ;;
    esac
    at "$1" nft -f - << END
table ip nat {
    chain before { type nat hook prerouting priority dstnat; $forward; }
    chain after { type nat hook postrouting priority srcnat; oifname "wan" $masquerade; }
}
table inet filter {
    chain forward {
        type filter hook forward priority filter; policy drop;
        ct state established,related accept
        ct status dnat accept
        iifname != "wan" accept
        meta l4proto ipv6-icmp accept
    }
    chain input {
        type filter hook input priority filter; policy drop;
        ct state established,related accept
        iifname != "wan" accept
        meta l4proto { icmp, ipv6-icmp } accept
    }
}
END
}

# Adds someone to the internet, behind a router of this kind.
site() { # whom, number of the network, kind of router
    local who=$1 n=$2 kind=$3
    local wan4=198.51.$((100 + n)) wan6=2001:db8:$n lan4=192.168.1 lan6=2001:db8:${n}00
    host "$who"
    if [ "$kind" = none ]; then
        wire "$who" eth0 $wan4.2/24 $wan6::2/64 internet "net$n" $wan4.1/24 $wan6::1/64
        gateway "$who" $wan4.1 $wan6::1
        return
    fi
    host "router$n"
    if [ "$kind" = carrier ]; then
        # A router behind another.
        host "carrier$n"
        wire "carrier$n" wan $wan4.2/24 $wan6::2/64 internet "net$n" $wan4.1/24 $wan6::1/64
        gateway "carrier$n" $wan4.1 $wan6::1
        router "carrier$n" cone
        wire "router$n" wan 100.64.0.2/24 $wan6:1::2/64 "carrier$n" lan 100.64.0.1/24 $wan6:1::1/64
        gateway "router$n" 100.64.0.1 $wan6:1::1
        ip -n internet route add $wan6:1::/64 via $wan6::2
        ip -n "carrier$n" route add $lan6::/64 via $wan6:1::2
    else
        wire "router$n" wan $wan4.2/24 $wan6::2/64 internet "net$n" $wan4.1/24 $wan6::1/64
        gateway "router$n" $wan4.1 $wan6::1
    fi
    router "router$n" "$kind"
    ip -n internet route add $lan6::/64 via $wan6::2
    # The same addresses behind all of them.
    wire "$who" eth0 $lan4.5/24 $lan6::5/64 "router$n" lan $lan4.1/24 $lan6::1/64
    gateway "$who" $lan4.1 $lan6::1
}

start() { # log, whom, command
    local log=$1 who=$2
    shift 2
    (exec ip netns exec "$who" "$@" > "/run/logs/$log" 2>&1) &
    pids+=($!)
}

# Waits until a log has this in it.
wait_for() { # log, text, seconds
    local i
    for ((i = 0; i < $3 * 20; i++)); do
        grep -q -- "$2" "/run/logs/$1" 2> /dev/null && return
        sleep 0.05
    done
    return 1
}

failed=0

# The frames per second the viewer gets, again: it still does.
still_watching() {
    local seen
    seen=$(wc -l < /run/logs/viewer)
    local i
    for ((i = 0; i < 100; i++)); do
        tail -n "+$((seen + 1))" /run/logs/viewer | grep -q "[1-9][0-9.]* fps" && return
        sleep 0.05
    done
    return 1
}

# Whether the viewer gets to see the sharer's stream, through these: `yes` or `no`.
check() { # outcome, description, the sharer's router, the viewer's, the sharer's address
    local outcome=$1 what=$2 sharer=$3 viewer=$4 address=$5 got=no
    [[ $what == *"$only"* ]] || return 0
    host internet
    site sharer 1 "$sharer"
    if [ "$viewer" = same ]; then
        host viewer
        # One network with the sharer: a bridge in the router.
        ip -n router1 link add br0 type bridge
        ip -n router1 addr flush dev lan
        ip -n router1 addr add 192.168.1.1/24 dev br0
        ip -n router1 addr add 2001:db8:100::1/64 dev br0 nodad
        wire viewer eth0 192.168.1.7/24 2001:db8:100::7/64 router1 lan2 0.0.0.0/32 fe80::2/64
        ip -n router1 link set lan master br0
        ip -n router1 link set lan2 master br0
        ip -n router1 link set br0 up
        gateway viewer 192.168.1.1 2001:db8:100::1
    else
        site viewer 2 "$viewer"
    fi
    ${before-:}
    local pids=()
    start sharer sharer "$bin/examples/replay" /run/stream.h265 60 0 auto "${bind-[::]:54287}"
    wait_for sharer "Replaying" 5
    start viewer viewer "$bin/examples/probe" "$address" /run/probe.h265
    if wait_for viewer "Connected to" 8 && wait_for viewer "[1-9][0-9.]* fps" 3; then
        got=yes
        if [ -n "${then-}" ]; then
            $then
            still_watching || got="not for long"
        fi
    fi
    finish "$(grep -m1 -o -E "Connected to [^;]*|Error: .*" /run/logs/viewer || true)"
}

# Whether a viewer on the internet gets to see the sharer's stream straight, once the sharer
# asked its router to forward the port: `yes`, `no`, or `not forwarded`.
check_forwarding() { # outcome, description, what the router answers (see fake-router.py), its kind
    local outcome=$1 what=$2 answers=$3 kind=${4-cone} got=no public wan=198.51.101.2
    [[ $what == *"$only"* ]] || return 0
    host internet
    site sharer 1 "$kind"
    site viewer 2 none
    [ "$kind" != carrier ] || wan=100.64.0.2
    local pids=()
    start router router1 python3 -I "$root/scripts/fake-router.py" 192.168.1.1 $wan "$answers"
    wait_for router "Router up" 5
    start sharer sharer env REMDES_OPEN_PORT=1 "$bin/examples/replay" /run/stream.h265 60 0 auto "[::]:54287"
    if wait_for sharer "Forwarded by\|Not forwarded" 15; then
        public=$(sed -n 's/^Forwarded by [^ ]* from //p' /run/logs/sharer)
        if [ -z "$public" ]; then
            got="not forwarded"
        else
            start viewer viewer "$bin/examples/probe" "$public" /run/probe.h265
            if wait_for viewer "Connected to" 8 && wait_for viewer "[1-9][0-9.]* fps" 3; then
                got=yes
            fi
        fi
    fi
    finish "$(grep -m1 -o -E "Forwarded by .*|Not forwarded: .*" /run/logs/sharer || true)"
}

# Says whether a case went as it should (from the caller's `outcome`, `got` and `what`), and
# clears it all away.
finish() { # how it went
    if [ "$got" = "$outcome" ]; then
        printf 'ok      %-72s %s\n' "$what" "$1"
    else
        printf 'FAILED  %-72s %s\n' "$what" "$1"
        tail -n 20 /run/logs/* | sed 's/^/        /'
        failed=1
    fi
    kill "${pids[@]}" 2> /dev/null || true
    wait "${pids[@]}" 2> /dev/null || true
    rm -f /run/logs/*
    local name
    for name in /run/netns/*; do
        ip netns delete "${name##*/}"
    done
}

# What the internet does to datagrams.
lossy() {
    local dev
    for dev in net1 net2; do
        at internet tc qdisc add dev $dev root netem delay 60ms 20ms loss 10%
    done
}

# The viewer's router reconnects, and forgets all it knew.
reconnect() {
    ip -n router2 link set wan down
    sleep 1
    ip -n router2 link set wan up
    ip -n router2 route add default via 198.51.102.1
    sleep 1
}

# The sharer's address on the internet, and behind its router.
public=198.51.101.2 public6=2001:db8:1::2 private=192.168.1.5 private6=2001:db8:100::5
check yes "nothing in between" none none $public
check yes "nothing in between, IPv6" none none $public6
check yes "viewer behind a router" none cone $public
check yes "viewer behind a symmetric router" none symmetric $public
check yes "viewer behind a router behind another" none carrier $public
check yes "sharer behind a router that forwards the port" forwarding cone $public
check yes "sharer behind a router that forwards the port, viewer behind a symmetric one" forwarding symmetric $public
check no "sharer behind a router that doesn't forward the port" cone cone $public
check no "sharer behind a firewall, IPv6" cone none $private6
check yes "both behind the same router" cone same $private
check yes "both behind the same router, IPv6" cone same $private6
bind=0.0.0.0:54287 check yes "sharer has IPv4 only" forwarding cone $public
before=lossy check yes "sharer behind a router that forwards, 10% loss, 120 ms round trip with jitter" forwarding cone $public
then=reconnect check yes "viewer's symmetric router reconnects" forwarding symmetric $public

# Or the sharer asks its router to forward the port, and viewers connect straight to it.
check_forwarding yes "sharer's router forwards when asked by PCP" pcp
check_forwarding yes "sharer's router forwards when asked by NAT-PMP, but not PCP" natpmp
check_forwarding yes "sharer's router forwards when asked by UPnP, and only that way" upnp
check_forwarding yes "sharer's router forwards by UPnP only for ever, and answers in chunks" upnp,permanent,chunked
check_forwarding yes "sharer's router forwards when asked by PCP, NAT-PMP or UPnP" pcp,natpmp,upnp
check_forwarding yes "sharer's router forwards another port by PCP: the port is taken" pcp,taken
check_forwarding yes "sharer's router forwards another port by NAT-PMP: the port is taken" natpmp,taken
check_forwarding yes "sharer's router forwards another port by UPnP: the port is taken" upnp,taken
check_forwarding "not forwarded" "sharer's router won't forward" pcp,natpmp,upnp,refuse
check_forwarding "not forwarded" "sharer's router can't be asked to forward" none
check_forwarding no "sharer's router forwards, but it's behind another" pcp carrier
exit $failed
