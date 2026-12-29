# heir user guide

heir keeps a virtual IP address on a healthy Linux node. Clients talk to that
address, and it moves to another node when the current one fails.

This guide sets up two web servers that share one address, then breaks things on
purpose to show what happens. The screens show real output from two CentOS
Stream 9 machines.

- [How it works](#how-it-works)
- [Install](#install)
- [Open the firewall](#open-the-firewall)
- [Configure two nodes](#configure-two-nodes)
- [Start and look](#start-and-look)
- [Add IPv6](#add-ipv6)
- [Try a failure](#try-a-failure)
- [Change the configuration](#change-the-configuration)
- [Monitor](#monitor)
- [Replace keepalived](#replace-keepalived)
- [Upgrade and remove](#upgrade-and-remove)
- [Troubleshooting](#troubleshooting)
- [Configuration reference](#configuration-reference)
- [Command reference](#command-reference)

## How it works

```
                 clients
                    |
             10.77.0.100   <- the virtual address, on one node at a time
              /           \
   node1 10.77.0.11    node2 10.77.0.12
   priority 150        priority 100
   nginx, heir         nginx, heir
```

Each node runs heir. The nodes talk to each other with VRRP, the same protocol
that keepalived and many routers use. Every node is in one of three states:

| State | Meaning |
|---|---|
| `MASTER` | holds the address and announces itself, once per second by default |
| `BACKUP` | healthy, waits for the master to go silent |
| `FAULT` | cannot serve: a check failed or the network is down |

The healthy node with the highest priority becomes master. If the master stops
or one of its checks fails, it says so and the next node takes over in less than
a second. If the master dies without a word, the others wait for about 3.6
seconds first.

## Install

You need two or more Linux nodes in the same network, each with its own address,
and one free address to share. Install heir on every node.

**CentOS Stream, RHEL, AlmaLinux, Rocky Linux 9:**

```
sudo dnf install https://github.com/partilian/heir/releases/download/v0.3.1/heir-0.3.1-1.el9.x86_64.rpm
```

**The same distributions, version 10:**

```
sudo dnf install https://github.com/partilian/heir/releases/download/v0.3.1/heir-0.3.1-1.el10.x86_64.rpm
```

**Debian and Ubuntu:**

```
curl -LO https://github.com/partilian/heir/releases/download/v0.3.1/heir_0.3.1-1_amd64.deb
sudo apt install ./heir_0.3.1-1_amd64.deb
```

**Anything else on x86-64:** use the static binary as the
[README](https://github.com/partilian/heir#start) describes.

![Installing the package on node1](images/install.svg)

The packages are not signed. They contain the program, a systemd service that is
not started yet, and an example configuration in `/etc/heir/heir.toml`.

## Open the firewall

VRRP is a protocol of its own, number 112, and not a TCP or UDP port. CentOS and
RHEL block it by default. **If you skip this step, both nodes become master.**

With firewalld, on every node:

```
sudo firewall-cmd --permanent --add-rich-rule='rule protocol value="vrrp" accept'
sudo firewall-cmd --reload
```

With ufw, add this line to `/etc/ufw/before.rules` before the final `COMMIT`,
then run `sudo ufw reload`:

```
-A ufw-before-input -p vrrp -j ACCEPT
```

For IPv6, add `-A ufw6-before-input -p vrrp -j ACCEPT` to
`/etc/ufw/before6.rules` as well. The firewalld rule covers both.

VRRP has no real protection against forged messages. heir ignores messages that
have none of its addresses, but anyone in the network can send one that does. Use
VRRP only in a network where you trust the other machines, or accept the protocol
only from your nodes.

## Configure two nodes

Edit `/etc/heir/heir.toml` on node1. Replace the interface and the address with
your own; `ip -br addr` shows what the node has.

```toml
[[instance]]
name = "web"
interface = "eth0"
vrid = 51                          # the same on both nodes
priority = 150
addresses = ["10.77.0.100/24"]     # the same on both nodes
checks = ["nginx"]

[[check]]
name = "nginx"
http = "http://127.0.0.1/"
```

Use the same file on node2, but with `priority = 100`.

`vrid` is a number from 1 to 255 that names this group of nodes. It should not be
used by another VRRP group in the same network, keepalived and routers included.
If it is, heir ignores the other group as long as it has none of the same
addresses, but other programs may be confused by heir.

Check the file before you use it. heir names the line and the mistake:

![A typo is found, then the file is correct](images/check-config.svg)

## Start and look

On both nodes:

```
sudo systemctl enable --now heir
sudo heir status
```

![node1 is master, node2 is backup](images/status.svg)

node1 has the higher priority, so it is master. The address now answers:

```
$ curl http://10.77.0.100/
hello from node1
```

## Add IPv6

IPv6 addresses go into an instance of their own, next to the first one:

```toml
[[instance]]
name = "web6"
interface = "eth0"
vrid = 51                          # may be the same as for IPv4
priority = 150
addresses = ["fd00::100/64"]
checks = ["nginx"]
```

Apply it with `sudo heir reload` on both nodes. The two instances work
separately. With the same priority and the same checks they normally end up on
the same node, but nothing forces them to.

What is different from IPv4:

- The nodes talk to each other from their link-local addresses, so `heir explain`
  shows addresses such as `fe80::1`. Every IPv6 interface has one.
- If you use `peers`, write either the link-local or the other addresses of all
  nodes, not a mixture. heir sends from the address that is most like theirs.
- Only VRRP version 3 works, and there is no `password`.
- After an interface comes up, the kernel first checks for a second or two that
  its address is unique. heir reports `FAULT` until then.
- The node does not use the shared address for connections of its own.

## Try a failure

Stop nginx on node1. After three failed checks, about three seconds, node1 gives
up the address and node2 takes it. The client gets its answer from node2.

`heir explain` tells what happened and when:

![nginx stops, node1 is in fault, node2 is master](images/failover.svg)

Start nginx again. node1 has the higher priority and takes the address back:

![node1 takes the address back](images/recovery.svg)

If you don't want the address to move back by itself, set `preempt = false` on
both nodes.

## Change the configuration

Edit the file, look at what would change, then apply it. The master keeps its
address while this happens.

![A dry run, the reload and the new state](images/reload.svg)

heir tries new and changed checks first. Here the port in the check is wrong.
Without this test, the mistake would have taken the address off the node:

![A reload is refused](images/reload-refused.svg)

`sudo systemctl reload heir` does the same as `sudo heir reload`.

- `addresses`, `advert_ms`, `password` and `peers` must match on all nodes, so
  change them on all nodes right after one another.
- While passwords differ, or only some nodes use `peers`, the nodes don't hear
  each other and more than one becomes master.
- Nodes recognize each other by at least one common address. If you replace all of
  them at once, each node works alone until the others have the new ones too.
- A different `interface`, `vrid` or `version` makes heir let go of the address
  for a moment.
- `metrics` and `runtime_dir` need `sudo systemctl restart heir`.

## Monitor

The log is in the journal:

```
sudo journalctl -u heir
```

Prometheus metrics are at `http://127.0.0.1:9650/metrics`:

![Metrics](images/metrics.svg)

To let a Prometheus server on another machine read them, set `metrics` to an
address it can reach, such as `"10.77.0.11:9650"`, and open that port only for
that server. Useful alerts:

```yaml
groups:
  - name: heir
    rules:
      - alert: HeirNoMaster
        expr: sum by (exported_instance) (heir_instance_state{state="master"}) == 0
        for: 10s
      - alert: HeirTwoMasters
        expr: sum by (exported_instance) (heir_instance_state{state="master"}) > 1
        for: 10s
      - alert: HeirFault
        expr: heir_instance_state{state="fault"} == 1
        for: 1m
```

Prometheus uses the label `instance` for the machine and therefore renames the
one from heir to `exported_instance`.

For scripts, `sudo heir status --json` prints everything that heir knows.

## Replace keepalived

heir and keepalived understand each other, so you can replace one node at a time.

1. Write `/etc/heir/heir.toml` on the backup node, using the table below.
2. Run `sudo heir check-config`.
3. Run `sudo systemctl disable --now keepalived`, then
   `sudo systemctl enable --now heir`. Never run both on one node.
4. `sudo heir explain` must show `BACKUP` and the other node as last heard. If it
   shows `MASTER`, stop heir and see [Troubleshooting](#troubleshooting).
5. Do the same on the master. Its address moves to the first node meanwhile.

| keepalived | heir |
|---|---|
| `interface` | `interface` |
| `virtual_router_id` | `vrid` |
| `priority` | `priority`, at most 254 |
| `advert_int 1` | `advert_ms = 1000` |
| `vrrp_version 2`, the default there | `version = 2` |
| `auth_type PASS`, `auth_pass` | `password` |
| `virtual_ipaddress` | `addresses`, always with a prefix such as `/24` |
| `unicast_peer` | `peers` |
| `nopreempt` | `preempt = false` |
| `vrrp_script`, `track_script` | `[[check]]`, `checks` |
| a script with a negative `weight` | `penalty` |

keepalived can carry IPv6 addresses along in an IPv4 instance with
`virtual_ipaddress_excluded`. heir cannot: give them an instance of their own on
all nodes, on the keepalived side too.

Load balancing (`virtual_server`) and `notify` scripts have no counterpart yet.
If you use them, stay with keepalived for now.

## Upgrade and remove

An upgrade does not restart heir, because that would move the address at a moment
that you did not choose. After the upgrade, restart the backup node first:

```
sudo systemctl restart heir
```

Removing the package (`sudo dnf remove heir`) stops heir and takes the address
off the node. An edited configuration stays, on CentOS and RHEL as
`/etc/heir/heir.toml.rpmsave`.

## Troubleshooting

Start with `sudo heir explain`. It names the reason for the current state.

### Both nodes are master

They don't hear each other. Here a firewall drops VRRP on node2:

![node2 has not heard node1 for some seconds](images/firewall.svg)

"Has been silent" or "no other master was heard", while the other node is
running, means that no messages arrive. Check, in this order:

1. The [firewall](#open-the-firewall) on both nodes.
2. That `interface`, `vrid` and `version` match.
3. `sudo tcpdump -ni eth0 'proto 112 or ip6 proto 112'` on the backup. The messages of the master must
   show up once per second. If they don't, the network drops multicast, which is
   common in clouds. Use `peers` to send them directly.

"Ignoring packets from ...: password" (or `version`, `checksum`) in the history
means that messages arrive but do not fit the settings of this node.

`other_addresses` means that the other node has none of the addresses of this
one. Either `addresses` differ by mistake, or another group uses the same `vrid`.

### The state is FAULT

| Reason | What to do |
|---|---|
| `check ... failed` | the history shows the error; fix the service or the check |
| `there is no interface ...` | compare `interface` with the output of `ip -br addr` |
| `interface ... is down` | check the cable or the virtual network |
| `interface ... has no address of its own` | give the node its own address, besides the shared one |
| `the kernel still checks whether ... is unique` | wait a second or two. If it stays, another machine has the same address |
| `... is already on ..., but heir did not put it there` | something else manages the address. Remove it from the network settings or stop keepalived, then `ip addr del` |

### The address moves, but clients still reach the old node

heir announces the new place of the address with ARP, or with neighbor
advertisements for IPv6. Some clouds and switches
ignore that. In a cloud, a shared address usually has to be moved through the
API of the provider, which heir cannot do yet.

### A command says "cannot reach the daemon"

Use `sudo`. If that does not help, heir is not running: see
`systemctl status heir`.

## Configuration reference

General settings, at the top of the file:

| Setting | Default | Meaning |
|---|---|---|
| `metrics` | `"127.0.0.1:9650"` | where to serve metrics; `""` turns them off |
| `runtime_dir` | `"/run/heir"` | the control socket and the notes about added addresses; best kept in memory, as `/run` is |

`[[instance]]`, one for each group of addresses that move together:

| Setting | Default | Meaning |
|---|---|---|
| `name` | required | letters, digits, `-` and `_` |
| `interface` | required | the network interface that gets the addresses |
| `vrid` | required | 1 to 255, the same on all nodes, unique in the network for each of IPv4 and IPv6 |
| `addresses` | required | IPv4 or IPv6 addresses with a prefix, the same on all nodes; one kind per instance |
| `priority` | `100` | 1 to 254, the highest healthy node is master |
| `checks` | none | names of the checks that this instance depends on |
| `preempt` | `true` | take the address back from a node with a lower priority |
| `advert_ms` | `1000` | time between messages; lower values detect a dead node faster |
| `peers` | none | addresses of the other nodes, to send to them instead of using multicast |
| `version` | `3` | VRRP version, 2 or 3; IPv6 needs 3 |
| `password` | none | up to 8 characters, version 2 only, sent in clear text |

`[[check]]`, with exactly one of `command`, `tcp` and `http`:

| Setting | Default | Meaning |
|---|---|---|
| `name` | required | letters, digits, `-` and `_` |
| `http` | | a URL; status 200 to 399 passes. https is not supported yet |
| `tcp` | | `"host:port"`; passes if the connection opens |
| `command` | | a list such as `["/usr/bin/pgrep", "nginx"]`; exit code 0 passes |
| `interval_ms` | `1000` | time between two runs |
| `timeout_ms` | `1000` | a run that takes longer has failed |
| `fall` | `3` | failures in a row until the check counts as failed |
| `rise` | `2` | successes in a row until it passes again |
| `penalty` | none | on failure, lower the priority by this much instead of going to `FAULT` |

Use `penalty` if a bad node is better than none. With `priority = 150` and
`penalty = 60` the node drops to 90 and hands over to a healthy node with 100.
If there is no other node, it keeps the address.

## Command reference

| Command | Meaning |
|---|---|
| `heir status` | the state of every instance and check |
| `heir status --json` | the same with all details, for scripts |
| `heir explain [INSTANCE]` | the reason for the state and the history |
| `heir check-config [FILE]` | look for mistakes, change nothing |
| `heir reload` | apply the changed file without a restart |
| `heir reload --dry-run` | only show what would change |
| `heir reload --force` | apply it even if a new check fails right now |
| `heir run [FILE]` | run in the foreground; the service does this |
| `heir --version` | the version |

`--socket PATH` tells the client commands where the daemon is, if `runtime_dir`
was changed.
