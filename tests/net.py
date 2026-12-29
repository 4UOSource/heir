#!/usr/bin/env python3
"""End-to-end tests in network namespaces, also against a real keepalived.

Needs root, iproute2, ping and keepalived. Meant for a throwaway container:
  python3 tests/net.py target/debug/heir [test name ...]
Every test gets its own network, so they run at the same time.
"""
import inspect, json, os, signal, subprocess, sys, tempfile, time, traceback
from concurrent.futures import ThreadPoolExecutor

HEIR = os.path.abspath(sys.argv[1])
VIP = "10.0.0.100"


def sh(cmd, check=True):
    r = subprocess.run(cmd, shell=True, capture_output=True, text=True)
    if check and r.returncode:
        raise RuntimeError(f"{cmd}: {r.stderr}")
    return r.stdout


def until(what, cond, timeout=10):
    start = time.monotonic()
    while time.monotonic() - start < timeout:
        if cond():
            return time.monotonic() - start
        time.sleep(0.02)
    raise AssertionError(f"not within {timeout} s: {what}")


def stays(what, cond, seconds):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        assert cond(), f"did not last: {what}"
        time.sleep(0.05)


class Net:
    """Nodes a and b and a client c on one bridge, which has its own namespace."""

    def __init__(self, name, six=False):
        self.id = name
        self.six = six
        self.vip, self.prefix = ("fd00::100", "/64") if six else (VIP, "/24")
        self.dir = tempfile.mkdtemp()
        self.procs = {}
        sh(f"ip netns add {name}sw && ip -n {name}sw link add name sw0 type bridge && ip -n {name}sw link set sw0 up")
        for i, n in enumerate("abc", 1):
            ns = f"{name}{n}"
            sh(f"ip netns add {ns} && ip -n {ns} link set lo up")
            sh(f"ip -n {name}sw link add p{n} type veth peer name eth0 netns {ns}")
            sh(f"ip -n {name}sw link set p{n} master sw0 up")
            if six:
                # link-local addresses that are easy to read, instead of random ones
                sh(f"ip -n {ns} link set eth0 addrgenmode none")
                sh(f"ip -n {ns} addr add fd00::{i}/64 dev eth0 nodad && ip -n {ns} addr add fe80::{i}/64 dev eth0 nodad")
            sh(f"ip -n {ns} addr add 10.0.0.{i}/24 dev eth0 && ip -n {ns} link set eth0 up")

    def close(self):
        for p in self.procs.values():
            p.kill()
            p.wait()
        for n in ("a", "b", "c", "sw"):
            sh(f"ip netns del {self.id}{n}", check=False)

    def spawn(self, n, argv):
        log = open(f"{self.dir}/{n}.log", "a")
        self.procs[n] = subprocess.Popen(
            ["ip", "netns", "exec", f"{self.id}{n}", *argv], stdout=log, stderr=log)

    def config(self, n, priority=150, extra="", tail="", advert=200, addresses=None, name="web", vrid=51):
        addresses = addresses or [self.vip + self.prefix]
        with open(f"{self.dir}/{n}.toml", "w") as f:
            f.write(f"""runtime_dir = "{self.dir}/{n}"
[[instance]]
name = "{name}"
interface = "eth0"
vrid = {vrid}
priority = {priority}
advert_ms = {advert}
addresses = {json.dumps(addresses)}
{extra}
{tail}""")

    def heir(self, n, priority, extra="", tail="", advert=200, wait=True):
        self.config(n, priority, extra, tail, advert)
        self.spawn(n, [HEIR, "run", f"{self.dir}/{n}.toml"])
        if wait:
            until(f"heir {n} answers", lambda: self.state(n))

    def keepalived(self, n, priority, version, body=""):
        path = f"{self.dir}/{n}.conf"
        with open(path, "w") as f:
            f.write(f"""global_defs {{ vrrp_version {version} }}
vrrp_instance web {{
  state BACKUP
  interface eth0
  virtual_router_id 51
  priority {priority}
  advert_int 1
  virtual_ipaddress {{ {self.vip}{self.prefix} }}
  {body}
}}""")
        os.chmod(path, 0o644)
        self.spawn(n, ["keepalived", "-n", "-l", "-P", "-f", path, "-p", f"{self.dir}/{n}.pid",
                       "-r", f"{self.dir}/{n}.vpid", "-b", f"{self.dir}/{n}.bpid", "-c", f"{self.dir}/{n}.cpid"])

    def cli(self, n, *args):
        return subprocess.run([HEIR, *args, "--socket", f"{self.dir}/{n}/heir.sock"],
                              capture_output=True, text=True).stdout.replace("fe80::", "fd00::")

    def reload(self, n, *args):
        """Returns the exit code and what heir reload printed."""
        r = subprocess.run([HEIR, "reload", *args, "--socket", f"{self.dir}/{n}/heir.sock"],
                           capture_output=True, text=True)
        return r.returncode, r.stdout + r.stderr

    def addresses(self, n):
        out = json.loads(sh(f"ip -n {self.id}{n} {'-6' if self.six else '-4'} -j addr show eth0"))
        return {a["local"] for i in out for a in i.get("addr_info", []) if not a["local"].startswith("fe80")}

    def report(self, n):
        out = self.cli(n, "status", "--json")
        return json.loads(out)["instances"][0] if out else None

    def state(self, n):
        r = self.report(n)
        return r and r["state"]

    def has(self, n):
        return f" {self.vip}/" in sh(f"ip -n {self.id}{n} addr show eth0", check=False)

    def owner(self):
        return "".join(n for n in "ab" if self.has(n))

    def ping(self, target=None):
        target = target or self.vip
        return subprocess.run(["ip", "netns", "exec", f"{self.id}c", "ping", "-c1", "-W1", "-q", target],
                              capture_output=True).returncode == 0

    def mac(self, n):
        return json.loads(sh(f"ip -n {self.id}{n} -j link show eth0"))[0]["address"]

    def neighbor(self):
        """Where the client believes the address to be."""
        return sh(f"ip -n {self.id}c neigh show {self.vip} dev eth0")

    def stop(self, n, sig=signal.SIGTERM):
        p = self.procs.pop(n)
        p.send_signal(sig)
        p.wait(10)


def pair(net, **kw):
    net.heir("a", 150, **kw)
    net.heir("b", 100, **kw)
    until("a is master", lambda: net.state("a") == "master" and net.state("b") == "backup")
    assert net.owner() == "a"


def test_crash(net):
    """A killed master is replaced, and the client reaches the new one."""
    pair(net)
    assert net.ping()
    net.stop("a", signal.SIGKILL)
    took = until("b is master", lambda: net.state("b") == "master")
    assert 0.4 < took < 1.2, took
    # the dead daemon cannot remove its address, a dead machine would not answer
    sh(f"ip -n {net.id}sw link set pa down")
    until("the client reaches b", net.ping, 3)
    # a new daemon cleans up what the killed one left, then takes over again
    sh(f"ip -n {net.id}sw link set pa up")
    assert net.has("a")
    net.heir("a", 150)
    until("a is back", lambda: net.owner() == "a" and net.state("a") == "master")
    assert "left by an earlier run" in open(f"{net.dir}/a.log").read()


def test_stop(net):
    """A stopped master hands over at once and leaves nothing behind."""
    pair(net, advert=1000)
    net.stop("a")
    assert not net.has("a")
    took = until("b is master", lambda: net.state("b") == "master")
    assert took < 1.0, took
    assert "10.0.0.1 stepped down" in net.cli("b", "explain")
    until("the client reaches b", net.ping, 3)


def test_check(net):
    """A failed check moves the address, a recovered one brings it back."""
    flag = f"{net.dir}/ok"
    open(flag, "w").close()
    tail = f'[[check]]\nname = "app"\ncommand = ["test", "-e", "{flag}"]\ninterval_ms = 50\n'
    net.heir("a", 150, 'checks = ["app"]', tail)
    net.heir("b", 100)
    until("a is master", lambda: net.state("a") == "master" and net.owner() == "a")
    os.remove(flag)
    until("b took over", lambda: net.owner() == "b")
    assert net.state("a") == "fault"
    assert "check app failed" in net.cli("a", "explain")
    open(flag, "w").close()
    until("a took over", lambda: net.owner() == "a")
    assert "our priority 150 is above 100 of 10.0.0.2" in net.cli("a", "explain")


def test_penalty(net):
    """With a penalty the priority drops, but a lone node keeps serving."""
    flag = f"{net.dir}/ok"
    tail = f'[[check]]\nname = "app"\npenalty = 60\ncommand = ["test", "-e", "{flag}"]\ninterval_ms = 50\n'
    net.heir("a", 150, 'checks = ["app"]', tail)
    until("a serves alone", lambda: net.owner() == "a")
    assert net.report("a")["priority"] == 90
    net.heir("b", 100)
    until("b took over", lambda: net.owner() == "b" and net.state("a") == "backup")
    net.stop("b")
    until("a serves again", lambda: net.owner() == "a")


def test_late_goodbye(net):
    """Two masters, and the wrong one is stopped: clients must return to a."""
    pair(net)
    time.sleep(5.2)
    assert net.ping()
    for x in "ab":
        sh(f"ip -n {net.id}sw link set p{x} type bridge_slave isolated on")
    until("the client has been sent to b", lambda: net.mac("b") in net.neighbor())
    net.procs["b"].send_signal(signal.SIGSTOP)
    for x in "ab":
        sh(f"ip -n {net.id}sw link set p{x} type bridge_slave isolated off")
    net.procs["b"].send_signal(signal.SIGTERM)
    net.procs["b"].send_signal(signal.SIGCONT)
    until("only a has it", lambda: net.owner() == "a")
    until("the client knows a", lambda: net.mac("a") in net.neighbor(), 0.5)


def test_ka_winner(net):
    """heir yields to a keepalived that never noticed: clients must return to it."""
    net.keepalived("b", 200, 3)
    until("b is master", lambda: net.owner() == "b", 15)
    net.heir("a", 100, advert=1000)
    time.sleep(6)
    assert net.ping()
    for x in "ab":
        sh(f"ip -n {net.id}sw link set p{x} type bridge_slave isolated on")
    until("the client has been sent to a", lambda: net.mac("a") in net.neighbor())
    for x in "ab":
        sh(f"ip -n {net.id}sw link set p{x} type bridge_slave isolated off")
    until("only b has it", lambda: net.owner() == "b", 3)
    until("the client knows b", lambda: net.mac("b") in net.neighbor(), 1)


def test_nopreempt(net):
    pair(net, extra="preempt = false")
    net.stop("a")
    until("b took over", lambda: net.owner() == "b")
    net.heir("a", 150, "preempt = false")
    stays("b keeps the address", lambda: net.owner() == "b", 2)


def test_repair(net):
    """An address removed by someone else comes back."""
    pair(net)
    sh(f"ip -n {net.id}a addr del {VIP}/24 dev eth0")
    until("the address is back", lambda: net.has("a"), 2)
    until("it is recorded", lambda: "put it back" in net.cli("a", "explain"), 2)
    assert net.state("b") == "backup"


def test_partition(net):
    """Cut off from each other both serve; afterwards one yields and says why."""
    pair(net)
    time.sleep(5.2)  # until a has made its last announcement of the takeover
    assert net.ping()
    sh(f"ip -n {net.id}sw link set pb type bridge_slave isolated on")
    sh(f"ip -n {net.id}sw link set pa type bridge_slave isolated on")
    until("both are masters", lambda: net.owner() == "ab")
    until("the client has been sent to b", lambda: net.mac("b") in net.neighbor(), 3)
    sh(f"ip -n {net.id}sw link set pa type bridge_slave isolated off")
    sh(f"ip -n {net.id}sw link set pb type bridge_slave isolated off")
    until("one is left", lambda: net.owner() == "a", 3)
    # b has told everybody that the address is there; a has to correct that
    until("the client knows a", lambda: net.mac("a") in net.neighbor(), 0.5)
    assert net.ping()
    assert net.report("b")["conflicts"] > 0
    assert "10.0.0.1 has priority 150, ours is 100" in net.cli("b", "explain")


def test_link(net):
    """Losing the link or the whole interface is a fault, and it heals."""
    pair(net)
    sh(f"ip -n {net.id}sw link set pa down")
    until("a is in fault", lambda: net.state("a") == "fault" and net.owner() == "b")
    assert "interface eth0 is down" in net.cli("a", "explain")
    sh(f"ip -n {net.id}sw link set pa up")
    until("a is back", lambda: net.owner() == "a")
    sh(f"ip -n {net.id}a link del eth0")
    until("a is in fault", lambda: net.state("a") == "fault" and net.owner() == "b")
    sh(f"ip -n {net.id}sw link add pa type veth peer name eth0 netns {net.id}a")
    sh(f"ip -n {net.id}sw link set pa master sw0 up")
    sh(f"ip -n {net.id}a addr add 10.0.0.1/24 dev eth0 && ip -n {net.id}a link set eth0 up")
    until("a works on the new interface", lambda: net.owner() == "a")


def test_claim_race(net):
    """The interface goes away just when b wants to put the address on it.
    Once it is back, b must not sit out the pause after a failed attempt."""
    for _ in range(3):
        pair(net, advert=300)
        net.procs["a"].send_signal(signal.SIGTERM)
        sh(f"ip -n {net.id}b link del eth0")
        sh(f"ip -n {net.id}sw link add pb type veth peer name eth0 netns {net.id}b")
        sh(f"ip -n {net.id}sw link set pb master sw0 up")
        sh(f"ip -n {net.id}b addr add 10.0.0.2/24 dev eth0 && ip -n {net.id}b link set eth0 up")
        took = until("b has the address", lambda: net.owner() == "b" and net.state("b") == "master")
        # with IPv6, the kernel first checks the new link-local address for duplicates
        assert took < (5 if net.six else 3), took
        assert "Cannot assign" not in net.cli("b", "explain")
        net.stop("a")
        net.stop("b")


def test_foreign(net):
    """An address that heir did not add is never removed by it."""
    sh(f"ip -n {net.id}a addr add {VIP}/24 dev eth0")
    net.heir("a", 150)
    until("a reports it", lambda: "heir did not put it there" in net.cli("a", "explain"))
    stays("the address stays", lambda: net.has("a"), 1)
    net.stop("a")
    assert net.has("a")


def test_password(net):
    """A wrong password is named instead of silently making two masters."""
    net.heir("a", 150, 'version = 2\npassword = "one"', advert=1000)
    net.heir("b", 100, 'version = 2\npassword = "two"', advert=1000)
    until("it is named", lambda: "password" in net.cli("b", "explain"))


FORGE = """
import socket, struct
src, dst = socket.inet_aton("10.0.0.3"), socket.inet_aton("224.0.0.18")
s = socket.socket(socket.AF_INET, socket.SOCK_RAW, 112)
s.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_TTL, 255)
s.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_IF, src)
def send(priority, interval_cs, addresses):
    body = b"".join(map(socket.inet_aton, addresses))
    head = lambda c: struct.pack("!BBBBHH", 0x31, 51, priority, len(addresses), interval_cs, c)
    data = src + dst + struct.pack("!BBH", 0, 112, 8 + len(body)) + head(0) + body
    total = sum(struct.unpack(f"!{len(data) // 2}H", data))
    while total > 0xffff:
        total = (total & 0xffff) + (total >> 16)
    s.sendto(head(~total & 0xffff) + body, ("224.0.0.18", 0))
"""


def forge(net, code):
    """Sends hand-made advertisements from node c."""
    subprocess.run(["ip", "netns", "exec", f"{net.id}c", "python3", "-c", FORGE + code], check=True)


def test_strangers(net):
    """Correct packets of another group cannot take the address away."""
    pair(net)
    with Untouched(net):
        for priority, addresses in ((255, ["192.0.2.1"]), (0, ["192.0.2.1"]), (200, ["192.0.2.1", "192.0.2.2"])):
            forge(net, f"for _ in range(50): send({priority}, 4095, {addresses})")
    for n in "ab":
        assert net.report(n)["rejected"] == {"other_addresses": 150}, net.report(n)["rejected"]
        assert "does another group use the same vrid?" in net.cli(n, "explain")
    # one shared address is enough to belong together
    forge(net, f"send(200, 20, {['192.0.2.1', VIP]})")
    until("a yields", lambda: net.report("a")["transitions"]["backup"] == 2, 2)


def test_same_vrid(net):
    """Two groups with the same vrid by mistake: both keep working."""
    pair(net)
    net.config("c", 200, advert=200, addresses=("10.0.0.200/24",))
    with Untouched(net):
        net.spawn("c", [HEIR, "run", f"{net.dir}/c.toml"])
        until("c serves its own address", lambda: net.state("c") == "master", 3)
        stays("everyone is content", lambda: net.owner() == "a" and net.state("c") == "master", 2)
        assert "10.0.0.200" in net.addresses("c")


def test_reload_replace(net):
    """The only address is replaced by another one on both nodes."""
    pair(net)
    for n, priority in (("a", 150), ("b", 100)):
        net.config(n, priority, addresses=("10.0.0.150/24",))
        code, text = net.reload(n)
        assert code == 0, text
        time.sleep(1.5)
    until("only a has the new one", lambda: "10.0.0.150" in net.addresses("a") and net.state("b") == "backup")
    assert net.addresses("b") == {"10.0.0.2"}, net.addresses("b")
    assert not net.has("a")


def test_slow_disk(net):
    """A write that hangs forever stops neither the takeover nor the answers."""
    pair(net)
    os.mkfifo(f"{net.dir}/b/eth0-51.addresses")  # writing blocks until somebody reads
    net.stop("a")
    took = until("b took over", lambda: net.state("b") == "master" and net.has("b"), 3)
    assert took < 1, took
    net.config("b", 100, addresses=(VIP + "/24", "10.0.0.101/24"))
    start = time.monotonic()
    assert net.reload("b")[0] == 0
    assert time.monotonic() - start < 1
    until("the client reaches b", net.ping, 3)
    net.stop("b")
    assert net.addresses("b") == {"10.0.0.2"}, net.addresses("b")


def test_one_arp_socket(net):
    """Closing a packet socket stalls the daemon, so it must keep a single one."""
    sockets = lambda: len(open(f"/proc/{net.procs['a'].pid}/net/packet").readlines()) - 1
    net.config("a", addresses=[f"10.0.0.{n}/24" for n in range(100, 120)])
    net.spawn("a", [HEIR, "run", f"{net.dir}/a.toml"])
    until("a is master", lambda: net.owner() == "a")
    for _ in range(20):
        assert sockets() == 1, sockets()
        time.sleep(0.05)
    until("the client reaches the last address", lambda: net.ping("10.0.0.119"), 3)


def test_neighbors_ipv6(net):
    """Clients learn the new place at once, and a router stays a router."""
    mac, entry = net.mac, net.neighbor
    for n in "ab":
        sh(f"ip netns exec {net.id}{n} sh -c 'echo 1 > /proc/sys/net/ipv6/conf/all/forwarding'")
    pair(net)
    assert net.ping()
    assert mac("a") in entry(), entry()
    net.stop("a")
    until("b is master", lambda: net.state("b") == "master")
    # no ping here: only the announcement can have told the client
    until("the client knows b", lambda: mac("b") in entry(), 0.5)
    assert "router" in entry(), entry()
    # the node does not use the shared address for connections of its own
    route = sh(f"ip -n {net.id}b -6 route get fd00::3")
    assert "src fd00::2 " in route, route


def test_both_families_ipv6(net):
    """One daemon holds an IPv4 and an IPv6 address, with the same vrid."""
    second = '[[instance]]\nname = "four"\ninterface = "eth0"\nvrid = 51\npriority = {}\nadvert_ms = 200\naddresses = ["10.0.0.100/24"]\n'
    for n, priority in (("a", 150), ("b", 100)):
        net.config(n, priority, tail=second.format(priority))
        net.spawn(n, [HEIR, "run", f"{net.dir}/{n}.toml"])
        until(f"heir {n} answers", lambda: net.state(n))
    both = lambda n: net.has(n) and "inet 10.0.0.100/" in sh(f"ip -n {net.id}{n} addr show eth0")
    until("a has both", lambda: both("a") and not net.has("b"))
    assert net.ping() and net.ping("10.0.0.100")
    net.stop("a", signal.SIGKILL)
    sh(f"ip -n {net.id}sw link set pa down")
    until("b has both", lambda: both("b"), 3)
    until("the client reaches both", lambda: net.ping() and net.ping("10.0.0.100"), 3)
    assert "ignoring" not in net.cli("b", "explain")
    sh(f"ip -n {net.id}sw link set pa up")
    net.spawn("a", [HEIR, "run", f"{net.dir}/a.toml"])
    until("a has both again", lambda: both("a") and not net.has("b"))
    assert open(f"{net.dir}/a.log").read().count("left by an earlier run") == 2


def test_metrics(net):
    pair(net)
    text = sh(f"ip netns exec {net.id}a curl -s http://127.0.0.1:9650/metrics")
    assert 'heir_instance_state{instance="web",state="master"} 1' in text, text
    for line in text.splitlines():
        assert line.startswith("# ") or float(line.rsplit(" ", 1)[1]) >= 0, line
    # a client that says nothing must not delay the advertisements
    idle = subprocess.Popen(["ip", "netns", "exec", f"{net.id}a", "python3", "-c",
        "import socket,time\ns=[socket.create_connection(('127.0.0.1',9650)) for _ in range(20)]\ntime.sleep(3)"])
    stays("a stays master", lambda: net.owner() == "a", 3)
    idle.wait()


class Untouched:
    """Fails if the kernel reports that the address left node n, even briefly,
    or if any instance changed its state."""

    def __init__(self, net, n="a", ip=None):
        self.net, self.n, self.ip = net, n, ip or net.vip

    def __enter__(self):
        self.before = [self.net.report(n)["transitions"] for n in "ab"]
        self.path = f"{self.net.dir}/monitor"
        self.p = subprocess.Popen(["ip", "-n", self.net.id + self.n, "monitor", "address"],
                                  stdout=open(self.path, "w"))
        time.sleep(0.3)

    def __exit__(self, kind, *_):
        if not kind:
            time.sleep(1)
        self.p.kill()
        self.p.wait()
        if not kind:
            seen = open(self.path).read()
            assert not [x for x in seen.splitlines() if "Deleted" in x and f"{self.ip}/" in x], seen
            assert self.before == [self.net.report(n)["transitions"] for n in "ab"]


def test_reload_in_place(net):
    """Every setting that can change in place does, and nobody notices."""
    pair(net)
    tail = '[[check]]\nname = "app"\ncommand = ["true"]\ninterval_ms = 50\n'
    with Untouched(net):
        assert net.reload("a") == (0, "nothing has changed\n")
        net.config("a", 160, 'preempt = false\nchecks = ["app"]', tail, advert=1000, name="www")
        code, text = net.reload("a", "--dry-run")
        assert code == 0 and "priority 150 -> 160" in text and "check app: new" in text, text
        assert net.report("a")["priority"] == 150
        code, text = net.reload("a")
        assert code == 0 and "advert_ms 200 -> 1000" in text, text
        time.sleep(3)  # b must have learned the slower rhythm
    r = net.report("a")
    assert (r["name"], r["priority"]) == ("www", 160), r
    assert "configuration changed: name web -> www, priority 150 -> 160" in net.cli("a", "explain")
    # and back again, this time by signal
    with Untouched(net):
        net.config("a")
        net.procs["a"].send_signal(signal.SIGHUP)
        until("the signal worked", lambda: net.report("a")["priority"] == 150)


def test_reload_addresses(net):
    """Addresses come and go one by one; the others stay."""
    pair(net)
    with Untouched(net):
        net.config("a", addresses=(VIP + "/24", "10.0.0.101/24"))
        assert net.reload("a")[0] == 0
        until("it is added", lambda: "10.0.0.101" in net.addresses("a"), 1)
        until("the client reaches it", lambda: net.ping("10.0.0.101"), 3)
        net.config("a")
        assert net.reload("a")[0] == 0
        until("it is removed", lambda: "10.0.0.101" not in net.addresses("a"), 1)
    # The kernel removes 10.9.0.2 together with 10.9.0.1, the first one in its
    # subnet. heir has to put it back at once.
    net.config("a", addresses=(VIP + "/24", "10.9.0.1/24", "10.9.0.2/24"))
    assert net.reload("a")[0] == 0
    net.config("a", addresses=(VIP + "/24", "10.9.0.2/24"))
    assert net.reload("a")[0] == 0
    assert net.addresses("a") == {"10.0.0.1", VIP, "10.9.0.2"}, net.addresses("a")
    # a killed daemon still knows about addresses that came by reload
    net.stop("a", signal.SIGKILL)
    net.config("a", addresses=("10.0.0.105/24",))
    net.spawn("a", [HEIR, "run", f"{net.dir}/a.toml"])
    until("the old ones are gone", lambda: net.addresses("a") == {"10.0.0.1", "10.0.0.105"})


def test_reload_moves(net):
    """An address can move between instances; instances come and go."""
    second = '[[instance]]\nname = "db"\ninterface = "eth0"\nvrid = 52\nadvert_ms = 200\naddresses = {}\n'
    pair(net)
    net.config("a", addresses=(VIP + "/24", "10.0.0.101/24"), tail=second.format('["10.0.0.102/24"]'))
    assert net.reload("a")[0] == 0
    until("all are there", lambda: net.addresses("a") == {"10.0.0.1", VIP, "10.0.0.101", "10.0.0.102"})
    with Untouched(net):
        net.config("a", tail=second.format('["10.0.0.102/24", "10.0.0.101/24"]'))
        assert net.reload("a")[0] == 0
        assert net.addresses("a") == {"10.0.0.1", VIP, "10.0.0.101", "10.0.0.102"}
    with Untouched(net):
        net.config("a")
        assert net.reload("a")[0] == 0
        assert net.addresses("a") == {"10.0.0.1", VIP}
    # a new vrid is a new instance: this one does let go
    net.config("a", vrid=77)
    code, text = net.reload("a")
    assert code == 0 and "gives up its addresses" in text, text
    assert not net.has("a")


def test_reload_refused(net):
    """Whatever is wrong with the new file, the old settings stay in force."""
    pair(net)
    sh(f"ip -n {net.id}a addr add 10.0.0.120/24 dev eth0")
    bad = '[[check]]\nname = "app"\ntcp = "127.0.0.1:1"\ninterval_ms = 50\n'
    with Untouched(net):
        for kw, expected in [
            (dict(extra="priorty = 5"), "unknown field"),
            (dict(priority=255), "priority must be"),
            (dict(addresses=(VIP + "/24", "10.0.0.120/24")), "did not put it there"),
            (dict(addresses=(VIP + "/24", "10.0.0.1/24")), "did not put it there"),
            (dict(extra='checks = ["app"]', tail=bad), "check app fails right now"),
        ]:
            net.config("a", **kw)
            code, text = net.reload("a")
            assert code == 1 and expected in text, (kw, text)
        net.procs["a"].send_signal(signal.SIGHUP)
        time.sleep(0.5)
        with open(f"{net.dir}/a.toml") as f:
            text = f.read()
        with open(f"{net.dir}/a.toml", "w") as f:
            f.write('metrics = ""\n' + text)
        assert "only be changed by a restart" in net.reload("a")[1]
        with open(f"{net.dir}/a.toml", "w") as f:
            f.write(text)
        assert "warning: check app fails" in net.reload("a", "--dry-run")[1]
        assert "10.0.0.120" in net.addresses("a")
    assert "reload refused" in open(f"{net.dir}/a.log").read()
    code, text = net.reload("a", "--force")
    assert code == 0, text
    until("the forced check moved the address", lambda: net.owner() == "b")
    # the way back: a correct file heals it
    net.config("a")
    assert net.reload("a")[0] == 0
    until("a is back", lambda: net.owner() == "a")


def test_reload_priority(net):
    """Lowering the priority hands the address over."""
    pair(net)
    net.config("a", 50)
    assert net.reload("a")[0] == 0
    until("b took over", lambda: net.owner() == "b", 2)
    assert "our priority 100 is above 50 of 10.0.0.1" in net.cli("b", "explain")


def test_reload_unicast(net):
    """Both nodes switch to unicast without a change of master."""
    pair(net, advert=1000)
    with Untouched(net):
        for n, p, peer in (("a", 150, "10.0.0.2"), ("b", 100, "10.0.0.1")):
            net.config(n, p, f'peers = ["{peer}"]', advert=1000)
            code, text = net.reload(n)
            assert code == 0 and f"peers + {peer}" in text, text
        time.sleep(4)
    assert net.report("b")["last_heard"]["age_ms"] < 1500


def test_reload_ka(net):
    """What a keepalived backup does while the address lists differ."""
    net.keepalived("b", 100, 3)
    net.heir("a", 150, advert=1000)
    until("a is master", lambda: net.owner() == "a", 15)
    net.config("a", advert=1000, addresses=(VIP + "/24", "10.0.0.101/24"))
    assert net.reload("a")[0] == 0
    stays("only a serves", lambda: net.owner() == "a", 8)


def interop(net, version, kbody="", hbody="", heir_first=True):
    """heir and keepalived replace each other in both roles."""
    h, k = (150, 100) if heir_first else (100, 150)
    net.keepalived("b", k, version, kbody)
    net.heir("a", h, f"version = {version}\n{hbody}", advert=1000)
    first, second = ("a", "b") if heir_first else ("b", "a")
    until(f"{first} is master", lambda: net.owner() == first, 15)
    stays("it is stable", lambda: net.owner() == first, 4)
    r = net.report("a")
    assert not r["rejected"], r["rejected"]
    net.stop(first)
    until(f"{second} took over", lambda: net.owner() == second, 6)
    until("the client reaches it", net.ping, 3)
    if heir_first:
        net.heir("a", h, f"version = {version}\n{hbody}", advert=1000)
    else:
        net.keepalived("b", k, version, kbody)
    until(f"{first} took over again", lambda: net.owner() == first, 15)
    stays("it is stable", lambda: net.owner() == first, 3)


PASS = "authentication { auth_type PASS\n auth_pass secret\n }"
UNI = "unicast_src_ip 10.0.0.2\n unicast_peer { 10.0.0.1\n }"


def test_ka_v3_heir_first(net): interop(net, 3)
def test_ka_v3_ka_first(net): interop(net, 3, heir_first=False)
def test_ka_v2_heir_first(net): interop(net, 2, PASS, 'password = "secret"')
def test_ka_v2_ka_first(net): interop(net, 2, PASS, 'password = "secret"', heir_first=False)
def test_ka_v2_plain(net): interop(net, 2)
def test_ka_unicast_heir_first(net): interop(net, 3, UNI, 'peers = ["10.0.0.2"]')
def test_ka_unicast_ka_first(net): interop(net, 3, UNI, 'peers = ["10.0.0.2"]', heir_first=False)


def over_ipv6(test):
    """The same test with IPv6 addresses in place of the IPv4 ones."""
    source = inspect.getsource(test)
    for old, new in (("10.0.0.", "fd00::"), ("10.9.0.", "fd09::"), ("/24", "/64"), ("eth0-51.", "eth0-51-v6."),
                     (test.__name__, "translated")):
        source = source.replace(old, new)
    scope = dict(globals(), VIP="fd00::100", UNI=UNI.replace("10.0.0.", "fd00::"))
    exec(source, scope)
    return scope["translated"]


# These are about something that IPv6 does not have, or don't use addresses.
IPV4_ONLY = {"password", "strangers", "one_arp_socket", "metrics", "ka_v2_heir_first", "ka_v2_ka_first", "ka_v2_plain",
             "neighbors_ipv6", "both_families_ipv6"}


def run(item):
    n, (name, test) = item
    net = None
    start = time.monotonic()
    try:
        net = Net(f"t{n}", name.endswith("_ipv6"))
        test(net)
        return name, True, f"{time.monotonic() - start:.1f} s"
    except Exception:
        text = traceback.format_exc(limit=-3)
        for n in "ab":
            if net and os.path.exists(f"{net.dir}/{n}.log"):
                text += f"--- {n}\n" + open(f"{net.dir}/{n}.log").read()[-1500:]
        return name, False, text
    finally:
        if net:
            net.close()


if __name__ == "__main__":
    wanted = sys.argv[2:]
    tests = [(k[5:], v) for k, v in list(globals().items()) if k.startswith("test_")]
    tests += [(n + "_ipv6", over_ipv6(t)) for n, t in tests if n not in IPV4_ONLY]
    tests = [t for t in tests if not wanted or t[0] in wanted]
    with ThreadPoolExecutor(6) as pool:
        results = list(pool.map(run, enumerate(tests)))
    for name, ok, text in results:
        print("ok  " if ok else "FAIL", name, text)
    sys.exit(not all(ok for _, ok, _ in results))
