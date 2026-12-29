# Field test on two servers

This plan checks heir on real machines and a real network. It takes about an
hour of work, followed by a day in which the test runs by itself.

Every test says what to run, what should happen and how long the address may be
gone. The expected times were measured with two CentOS Stream 9 nodes in
containers and the default settings.

- [Before you start](#before-you-start)
- [Step 1: prepare](#step-1-prepare)
- [Step 2: install and configure](#step-2-install-and-configure)
- [Step 3: watch from a client](#step-3-watch-from-a-client)
- [Step 4: break things](#step-4-break-things)
- [Step 5: let it run for a day](#step-5-let-it-run-for-a-day)
- [Step 6: collect the results](#step-6-collect-the-results)
- [Clean up](#clean-up)

## Before you start

You need:

- two Linux machines in the same network that **nobody depends on**, with root
- a third machine in that network as a client; any Linux with `bash` and `ping`
- one free IPv4 address of that network. It must not be in the range that the
  DHCP server hands out
- a way to reach node1 and node2 without the network, such as the console of the
  hypervisor. One test takes the network away

Fill this in first. The commands below use these values:

| | Example | Yours |
|---|---|---|
| node1 | 192.0.2.11 | |
| node2 | 192.0.2.12 | |
| shared address, with prefix | 192.0.2.100/24 | |
| interface on the nodes | eth0 | |
| kind of machine | virtual (VMware, Proxmox, ...) or physical | |

**To stop at any time**, run `sudo systemctl disable --now heir` on both nodes.
That takes the shared address off. Nothing else on the machines was changed.

## Step 1: prepare

On **both nodes**, look at the name of the interface and its address:

```
ip -br addr
```

On **one node**, make sure that the shared address is free. There must be no
reply:

```
ping -c 3 192.0.2.100
```

On **one node**, check that nobody uses VRRP with the number 222 here. Install
tcpdump if it is missing, then listen for 15 seconds:

```
sudo timeout 15 tcpdump -ni eth0 'proto 112'
```

`0 packets captured` is what you want. If you see `vrid 222`, choose another
number from 1 to 255 for `vrid` in step 2.

## Step 2: install and configure

On **both nodes**, install the package:

```
# CentOS Stream, RHEL, AlmaLinux, Rocky Linux; write el10 instead of el9 for version 10
sudo dnf install https://github.com/partilian/heir/releases/download/v0.3.1/heir-0.3.1-1.el9.x86_64.rpm

# Debian, Ubuntu
curl -LO https://github.com/partilian/heir/releases/download/v0.3.1/heir_0.3.1-1_amd64.deb
sudo apt install ./heir_0.3.1-1_amd64.deb
```

On **both nodes**, allow VRRP in the firewall. With firewalld:

```
sudo firewall-cmd --permanent --add-rich-rule='rule protocol value="vrrp" accept'
sudo firewall-cmd --reload
```

For ufw see the [user guide](guide.md#open-the-firewall).

On **both nodes**, create the file that stands for a healthy service, and write
the configuration. Change `interface` and `addresses` first:

```
sudo touch /var/lib/heir-test-ok
sudo tee /etc/heir/heir.toml > /dev/null <<'EOF'
[[instance]]
name = "test"
interface = "eth0"
vrid = 222
priority = 150
addresses = ["192.0.2.100/24"]
checks = ["flag"]

[[check]]
name = "flag"
command = ["test", "-e", "/var/lib/heir-test-ok"]
EOF
```

On **node2 only**, lower the priority:

```
sudo sed -i 's/priority = 150/priority = 100/' /etc/heir/heir.toml
```

On **both nodes**, check the file and start:

```
sudo heir check-config
sudo systemctl enable --now heir
sleep 6; sudo heir status
```

Expected: node1 is `MASTER`, node2 is `BACKUP`. If both are `MASTER`, they don't
hear each other: see [Troubleshooting](guide.md#both-nodes-are-master) and don't
go on before that is solved. On VMware, multicast can be lost between hosts; set
`peers` on both nodes then.

## Step 3: watch from a client

On the **client**, start this and leave it running during step 4. It prints a
line whenever the address did not answer for more than half a second:

```
cat > gap.sh <<'EOF'
#!/bin/bash
last=$(date +%s%3N)
while true; do
  if ping -n -c 1 -W 0.3 "$1" > /dev/null 2>&1; then
    now=$(date +%s%3N)
    [ $((now - last)) -gt 500 ] && echo "$(date +%T)  no answer for $((now - last)) ms"
    last=$now
  fi
  sleep 0.1
done
EOF
bash gap.sh 192.0.2.100 | tee gap.log
```

## Step 4: break things

After each test, wait until node1 is `MASTER` again before the next one. Write
down what the client printed.

| Test | Address may be gone for | Measured in containers | Yours |
|---|---|---|---|
| 1. Stop heir | 1.5 s | 0.9 s | |
| 2. The service fails | 1.5 s | 0.9 s | |
| 3. heir crashes | 4 s | 2.5 s | |
| 4. Reload | not at all | not at all | |
| 5. The nodes lose sight of each other | 1 s | not at all | |
| 6. Network of node1 is gone | 5 s | 3.7 s | |
| 7. Power of node1 is gone | 5 s | 3.3 s | |
| 8. Restart node1 properly | 1.5 s | 0.8 s | |

The address also moves back to node1 after most tests. That should not
interrupt anything.

### Test 1: stop heir

On node1:

```
sudo systemctl stop heir; sleep 10; sudo systemctl start heir
```

Expected: node2 takes over at once. A few seconds after the start, node1 has the
address again. `sudo heir explain` on node2 says `stepped down`.

### Test 2: the service fails

On node1:

```
sudo rm /var/lib/heir-test-ok; sleep 10; sudo heir status; sudo touch /var/lib/heir-test-ok
```

Expected: node1 shows `FAULT` with `check flag failed`. About five seconds after
the file is back, node1 is `MASTER` again.

### Test 3: heir crashes

On node1:

```
sudo systemctl kill -s KILL heir
```

Expected: systemd starts it again after a second. It removes the address that it
had left behind, and is `MASTER` again within ten seconds.
`sudo journalctl -u heir -n 20` shows `left by an earlier run`.

### Test 4: reload

On node1:

```
sudo sed -i 's/priority = 150/priority = 160/' /etc/heir/heir.toml
sudo heir reload --dry-run
sudo heir reload
```

Expected: `priority 150 -> 160`, node1 stays `MASTER`, the client prints nothing.

### Test 5: the nodes lose sight of each other

This makes node2 deaf to VRRP for ten seconds. On node2:

```
sudo nft add table inet heirtest
sudo nft add chain inet heirtest in '{ type filter hook input priority -300; }'
sudo nft add rule inet heirtest in meta l4proto 112 drop
sleep 10; sudo heir status
sudo nft delete table inet heirtest
sleep 3; sudo heir status
```

Expected: node2 is `MASTER` as well while it is deaf, and `BACKUP` again three
seconds after. `sudo heir explain` on node2 mentions `Two masters were seen`.
A short interruption is fine here, because two machines answer for a while.
Afterwards the client must reach node1 again at once.

### Test 6: the network of node1 is gone

Pull the network cable of node1, or disconnect its network card in the
hypervisor. Wait for 20 seconds and connect it again. **Don't do this over SSH.**

Expected: node2 takes over within five seconds. On the console of node1,
`sudo heir status` shows `FAULT` with `interface ... is down`. After the
connection is back, node1 becomes `MASTER` again.

Some hypervisors keep the link up for the guest. Then both nodes are `MASTER`
until the connection is back. Note it if that happens.

### Test 7: the power of node1 is gone

Use *power off* in the hypervisor, not *shut down*, or pull the plug. Wait for 20
seconds and switch it on again.

Expected: node2 takes over within five seconds. node1 becomes `MASTER` again some
seconds after it has started.

### Test 8: restart node1 properly

On node1:

```
sudo systemctl reboot
```

Expected: node2 takes over at once, without waiting for a timeout.

## Step 5: let it run for a day

On **both nodes**, note the counters now:

```
curl -s http://127.0.0.1:9650/metrics | grep -E '^heir_(transitions|master_conflicts|packets_rejected|send_errors|address_repairs)' | tee ~/heir-before.txt
ps -o rss=,etime= -C heir | tee -a ~/heir-before.txt
```

Leave `gap.sh` running on the client and the machines alone for at least 24
hours. If they usually have a nightly backup, let it run: that is when delays
happen. Then run the same again, with `heir-after.txt` instead of
`heir-before.txt`, and compare the two:

```
cat ~/heir-before.txt ~/heir-after.txt
```

Expected: only the last line of each differs. The memory, the first number, should stay
below about 5000 (KiB). New transitions mean that the address moved without a
reason: `sudo heir explain` tells when and why.

## Step 6: collect the results

On **both nodes**:

```
sudo sh -c '
{
  date; uname -r; . /etc/os-release; echo "$PRETTY_NAME"; systemd-detect-virt
  heir --version; heir status --json; heir explain
  ip -s link; ip addr
  journalctl -u heir --no-pager
} > "/tmp/heir-$(uname -n).txt" 2>&1'
ls -l /tmp/heir-*.txt
```

Together with `gap.log` from the client and the filled table, this is all that is
needed to judge the test. The files contain host names, IP addresses and hardware
addresses. Read them before you hand them to anybody, and don't put them into a
public issue as they are.

## Clean up

On **both nodes**:

```
sudo systemctl disable --now heir
sudo rm -f /var/lib/heir-test-ok
sudo dnf remove heir        # or: sudo apt purge heir
sudo rm -rf /etc/heir
sudo firewall-cmd --permanent --remove-rich-rule='rule protocol value="vrrp" accept'
sudo firewall-cmd --reload
```
