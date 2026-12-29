<p><a href="https://partilian.github.io/heir/"><picture><source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/partilian/heir/main/docs/images/banner-dark.svg"><img src="https://raw.githubusercontent.com/partilian/heir/main/docs/images/banner-light.svg" alt="heir: when a node falls, another inherits its address" width="100%"></picture></a></p>

[![CI](https://github.com/partilian/heir/actions/workflows/ci.yml/badge.svg)](https://github.com/partilian/heir/actions/workflows/ci.yml)

heir keeps a virtual IP on a healthy Linux node. When the node that holds the
address fails, another one inherits it. It speaks VRRP for IPv4 and
IPv6, so it can work next to keepalived while you replace it node by node.

**[partilian.github.io/heir](https://partilian.github.io/heir/)** has a demo that
you can break, and the documentation.

It can always say why the address is where it is:

```
$ heir explain
web is BACKUP since 2026-12-28 09:02:11 UTC: healthy, listening for a master.
This node does not hold 10.0.0.100/24 on eth0.
Last heard: 10.0.0.2 with priority 100, 0.412 s ago.
Check nginx: ok (ok).
History (UTC):
  2026-12-28 09:01:40  check nginx failed: HTTP status 503
  2026-12-28 09:01:40  master -> fault: check nginx failed
  2026-12-28 09:02:11  check nginx passes: ok
  2026-12-28 09:02:11  fault -> backup: healthy, listening for a master
```

This is an early version. Try it on a test network before trusting it with
anything important.

## Start

**The [user guide](https://partilian.github.io/heir/guide.html) leads through the setup of two nodes, with
screens.** It also covers firewalls, monitoring and troubleshooting. The
[field test](https://partilian.github.io/heir/field-test.html) helps to try heir on two servers of your own
before you trust it.

There are packages for CentOS Stream, RHEL, AlmaLinux and Rocky Linux 9 and 10,
and for Debian and Ubuntu, on the
[release page](https://github.com/partilian/heir/releases/latest). On anything
else with x86-64, use the static binary:

```
curl -LO https://github.com/partilian/heir/releases/latest/download/heir-x86_64-linux.tar.gz
tar xzf heir-x86_64-linux.tar.gz && cd heir
```

Elsewhere, build it with `cargo build --release` and use `target/release/heir`
instead of `heir` below. Then, on each node:

```
sudo install heir /usr/local/bin/
sudo install -D -m 600 heir.example.toml /etc/heir/heir.toml   # then edit it
sudo heir check-config
sudo install -m 644 heir.service /etc/systemd/system/
sudo systemctl enable --now heir
```

All options are in [heir.example.toml](heir.example.toml). heir needs root, or
the capabilities `CAP_NET_ADMIN` and `CAP_NET_RAW`.

| Command | What it does |
|---|---|
| `heir status` | the current state, `--json` for scripts |
| `heir explain` | the reason for it and the history |
| `heir reload` | applies the changed configuration without a restart |
| `heir check-config` | finds mistakes in the configuration |
| `heir run` | runs the daemon in the foreground |

Prometheus metrics are at `http://127.0.0.1:9650/metrics`. Good things to alert
on: `heir_instance_state{state="fault"} == 1` and an increase of
`heir_master_conflicts_total` or `heir_packets_rejected_total`.

## Changing the configuration

Edit the file, look at what would change, then apply it:

```
$ sudo heir reload --dry-run
instance web (vrid 51 on eth0): priority 150 -> 120
instance web (vrid 51 on eth0): addresses + 10.0.0.101/24
$ sudo heir reload
```

`systemctl reload heir` and SIGHUP do the same. The master stays master and
keeps its addresses, unless the change itself says otherwise, such as a priority
below that of another node.

- If the file has a mistake, or an address in it is already in use on the
  interface, nothing is changed.
- New and changed checks are tried first. If one fails, nothing is changed
  either; `--force` overrides that.
- A different `interface`, `vrid` or `version` makes it a new instance: the old
  one gives up its addresses and the new one waits for a master first.
- `runtime_dir` and `metrics` need a restart.
- Settings that nodes must share (`advert_ms`, `password`, `peers`, `addresses`)
  should be changed on all of them right after one another. While passwords
  differ, or only some nodes use `peers`, the nodes don't hear each other and
  more than one becomes master.

## Replacing keepalived

Replace the backup node first. Use the same values on both sides:

| keepalived | heir |
|---|---|
| `virtual_router_id` | `vrid` |
| `priority` | `priority` |
| `advert_int 1` | `advert_ms = 1000` |
| `vrrp_version 2` (its default) | `version = 2` (heir defaults to 3) |
| `auth_type PASS`, `auth_pass` | `password` |
| `unicast_peer` | `peers` |
| `nopreempt` | `preempt = false` |
| `vrrp_script` | `[[check]]` |
| a script with a negative `weight` | `penalty` |

## Behaviour worth knowing

- The address moves after about 3.6 missed `advert_ms` when a node dies, and
  almost at once when heir is stopped or a check fails.
- If something removes the address from the master, heir puts it back.
- heir never removes an address that it did not add. It reports a fault instead.
- After a crash, the next start removes the addresses that the old process left.
- If the nodes cannot reach each other, both become master. VRRP cannot prevent
  that. heir notices when the connection is back and records the conflict.
- VRRP has no real authentication; the version 2 password is sent in the clear.
  Allow protocol 112 only between the nodes.

## Not there yet

Load balancing (LVS), HTTPS checks, notification scripts, moving addresses
through cloud APIs.

## Packages

[packaging](packaging/README.md) describes how the packages are built and
published.

## Tests

`cargo test` covers the protocol and the state machine. `tests/net.py` builds
small networks out of namespaces and checks real failovers, including both
directions against keepalived. Both run on every push. To run the network tests
yourself, be root in a disposable container:

```
python3 tests/net.py target/debug/heir
```

## License

Copyright (C) 2026 partilian. heir is free software under the
[GNU General Public License](LICENSE), version 2 or, at your option, any later
version. It comes without any warranty.
