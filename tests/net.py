#!/usr/bin/env python3
"""End-to-end tests in network namespaces, also against a real keepalived.

Needs root, iproute2, ping and keepalived. Meant for a throwaway container:
  python3 tests/net.py target/debug/heir [test name ...]
Every test gets its own network, so they run at the same time.
"""
import json, os, signal, subprocess, sys, tempfile, time, traceback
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

    def __init__(self, name):
        self.id = name
        self.dir = tempfile.mkdtemp()
        self.procs = {}
        sh(f"ip netns add {name}sw && ip -n {name}sw link add name sw0 type bridge && ip -n {name}sw link set sw0 up")
        for i, n in enumerate("abc", 1):
            ns = f"{name}{n}"
            sh(f"ip netns add {ns} && ip -n {ns} link set lo up")
            sh(f"ip -n {name}sw link add p{n} type veth peer name eth0 netns {ns}")
            sh(f"ip -n {name}sw link set p{n} master sw0 up")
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

    def heir(self, n, priority, extra="", tail="", advert=200, wait=True):
        with open(f"{self.dir}/{n}.toml", "w") as f:
            f.write(f"""runtime_dir = "{self.dir}/{n}"
[[instance]]
name = "web"
interface = "eth0"
vrid = 51
priority = {priority}
advert_ms = {advert}
addresses = ["{VIP}/24"]
{extra}
{tail}""")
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
  virtual_ipaddress {{ {VIP}/24 }}
  {body}
}}""")
        os.chmod(path, 0o644)
        self.spawn(n, ["keepalived", "-n", "-l", "-P", "-f", path, "-p", f"{self.dir}/{n}.pid",
                       "-r", f"{self.dir}/{n}.vpid"])

    def cli(self, n, *args):
        return subprocess.run([HEIR, *args, "--socket", f"{self.dir}/{n}/heir.sock"],
                              capture_output=True, text=True).stdout

    def report(self, n):
        out = self.cli(n, "status", "--json")
        return json.loads(out)["instances"][0] if out else None

    def state(self, n):
        r = self.report(n)
        return r and r["state"]

    def has(self, n):
        return f"inet {VIP}/" in sh(f"ip -n {self.id}{n} -4 addr show eth0", check=False)

    def owner(self):
        return "".join(n for n in "ab" if self.has(n))

    def ping(self, target=VIP):
        return subprocess.run(["ip", "netns", "exec", f"{self.id}c", "ping", "-c1", "-W1", "-q", target],
                              capture_output=True).returncode == 0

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
    sh(f"ip -n {net.id}sw link set pb type bridge_slave isolated on")
    sh(f"ip -n {net.id}sw link set pa type bridge_slave isolated on")
    until("both are masters", lambda: net.owner() == "ab")
    sh(f"ip -n {net.id}sw link set pa type bridge_slave isolated off")
    sh(f"ip -n {net.id}sw link set pb type bridge_slave isolated off")
    until("one is left", lambda: net.owner() == "a", 3)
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


def run(item):
    n, (name, test) = item
    net = None
    start = time.monotonic()
    try:
        net = Net(f"t{n}")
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
    tests = [t for t in tests if not wanted or t[0] in wanted]
    with ThreadPoolExecutor(6) as pool:
        results = list(pool.map(run, enumerate(tests)))
    for name, ok, text in results:
        print("ok  " if ok else "FAIL", name, text)
    sys.exit(not all(ok for _, ok, _ in results))
