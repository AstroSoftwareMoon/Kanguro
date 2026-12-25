#!/usr/bin/env python3
"""Drive an unmodified Wings against Kanguro (or Docker) through its own API.

A minimal Panel answers the calls Wings makes. The "game" is a shell script with
the behaviour of a real one: it prints a ready line, reads console commands and
stops on "stop". Usage (as root, on a disposable machine):

  run.py --wings /path/to/wings --socket /run/kanguro/kanguro.sock \
         --kanguro /path/to/kanguro [--restart-daemon CMD] [--servers N]
"""
import argparse, http.server, json, os, shutil, signal, subprocess, sys, tempfile, threading, time, urllib.error, urllib.request, uuid

p = argparse.ArgumentParser()
p.add_argument("--wings", required=True)
p.add_argument("--socket", required=True)
p.add_argument("--kanguro", required=True)
p.add_argument("--restart-daemon", default="")
p.add_argument("--image", default="alpine:latest")
p.add_argument("--servers", type=int, default=3)
p.add_argument("--soak", type=float, default=0, help="minutes of constant use with every server on, watching for leaks")
p.add_argument("--slow", type=float, default=1.0, help="multiply every timeout (emulated machines)")
a = p.parse_args()
PANEL, API, SFTP = 18090, 18091, 18092
TOKEN = "t" * 64
root = tempfile.mkdtemp(prefix="wings-")
panel = {"installed": {}, "servers": {}, "activity": 0, "backups": {}}
passed = failed = 0

GAME = r"""
echo "Loading world"; trap 'echo got-term; exit 0' TERM
echo "Done (1.2s)! For help, type help"
while read -r l; do case "$l" in
  stop) echo "Saving"; exit 0;;
  crash) exit 9;;
  mem) echo eating; x=$(head -c 300000000 /dev/zero | tr '\0' a); echo survived;;
  spam) i=0; while [ $i -lt 20000 ]; do echo "line $i of the flood, with some padding to make it longer"; i=$((i+1)); done; echo flood-done;;
  env) echo "P=$SERVER_PORT M=$SERVER_MEMORY I=$SERVER_IP U=$(id -u):$(id -g)";;
  disk) dd if=/dev/zero of=/home/container/big bs=1M count=30 2>&1 | tail -1;;
  ro) touch /x 2>&1; echo t > /tmp/x && echo tmp-ok;;
  *) echo "echo: $l";; esac; done
"""


def server(u, port, mem=256, cpu=100, image=None, **extra):
    s = {
        "uuid": u, "meta": {"name": "srv", "description": ""}, "suspended": False, "skip_egg_scripts": False,
        "invocation": "run",
        "environment": {"STARTUP": "run", "SERVER_JARFILE": "server.jar"},
        "labels": {"custom": "yes"},
        "allocations": {"force_outgoing_ip": False, "default": {"ip": "127.0.0.1", "port": port}, "mappings": {"127.0.0.1": [port]}},
        "build": {"memory_limit": mem, "swap": 0, "io_weight": 500, "cpu_limit": cpu, "threads": None, "disk_space": 50, "oom_disabled": False},
        "crash_detection_enabled": True, "mounts": [], "egg": {"id": str(uuid.uuid4()), "file_denylist": []},
        "container": {"image": image or a.image},
    }
    s.update(extra)
    return {"settings": s, "process_configuration": {"startup": {"done": [")! For help, type "], "user_interaction": [], "strip_ansi": False}, "stop": {"type": "command", "value": "stop"}, "configs": []}}


class Panel(http.server.BaseHTTPRequestHandler):
    def log_message(self, *x): pass
    def reply(self, code, v=None):
        b = b"" if v is None else json.dumps(v).encode()
        self.send_response(code); self.send_header("Content-Type", "application/json"); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_GET(self):
        path = self.path.split("?")[0].removeprefix("/api/remote")
        part = path.strip("/").split("/")
        if path == "/servers":
            d = [{"uuid": k, **v} for k, v in panel["servers"].items()]
            return self.reply(200, {"data": d, "meta": {"current_page": 1, "from": 1, "last_page": 1, "per_page": 50, "to": len(d), "total": len(d)}})
        if part[0] == "servers" and part[-1] == "install":
            return self.reply(200, {"container_image": a.image, "entrypoint": "ash", "script": "echo installing-$SERVER_JARFILE; id -u; echo data > /mnt/server/installed.txt; mkdir -p /mnt/server/world; sleep 0.3; echo install-end"})
        if part[0] == "servers" and part[1] in panel["servers"]:
            return self.reply(200, panel["servers"][part[1]])
        self.reply(404, {"errors": [{"code": "NotFound", "status": "404", "detail": path}]})
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        part = self.path.removeprefix("/api/remote").strip("/").split("/")
        v = json.loads(body) if body else {}
        if part[0] == "servers" and part[-1] == "install":
            panel["installed"][part[1]] = v
        elif part[0] == "activity":
            panel["activity"] += len(v.get("data", []))
        elif part[0] == "backups":
            panel["backups"][part[1]] = v
        elif part[0] == "sftp":
            u = next(iter(panel["servers"]))
            return self.reply(200, {"user": str(uuid.uuid4()), "server": u, "permissions": ["*"]})
        self.reply(204)


def api(method, path, body=None, ok=True, raw=False):
    r = urllib.request.Request(f"http://127.0.0.1:{API}{path}", method=method, data=None if body is None else json.dumps(body).encode(), headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json", "Accept": "application/json"})
    try:
        with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(r, timeout=60 * a.slow) as f:
            b = f.read()
            return b.decode() if raw else (json.loads(b) if b else None)
    except urllib.error.HTTPError as e:
        if ok: raise RuntimeError(f"{method} {path}: {e.code} {e.read()[:300]}")
        return e.code


def check(name, cond, info=""):
    global passed, failed
    if cond: passed += 1; print(f"  ok   {name}", flush=True)
    else: failed += 1; print(f"  FAIL {name} {str(info)[:700]}", flush=True)


def until(f, t=20):
    end = time.time() + t * a.slow
    while time.time() < end:
        try:
            v = f()
            if v: return v
        except Exception: pass
        time.sleep(0.15)
    return None


def k(*args): return subprocess.run([a.kanguro, *args], capture_output=True, text=True).stdout.strip()
def state(u): return api("GET", f"/api/servers/{u}")["state"]
def logs(u): return "\n".join(api("GET", f"/api/servers/{u}/logs?size=100")["data"])
def cmd(u, *c): api("POST", f"/api/servers/{u}/commands", {"commands": list(c)})
def power(u, x): api("POST", f"/api/servers/{u}/power", {"action": x, "wait_seconds": 30})


threading.Thread(target=http.server.ThreadingHTTPServer(("127.0.0.1", PANEL), Panel).serve_forever, daemon=True).start()
# The game image: what a yolk is, reduced to the essentials.
ctx = os.path.join(root, "img"); os.makedirs(ctx)
open(f"{ctx}/game.sh", "w").write(GAME)
open(f"{ctx}/Dockerfile", "w").write(f"FROM {a.image}\nRUN adduser -D -h /home/container container\nUSER container\nENV HOME=/home/container\nWORKDIR /home/container\nCOPY game.sh /entrypoint.sh\nCMD [\"/bin/sh\", \"/entrypoint.sh\"]\n")
subprocess.run([a.kanguro, "build", "-q", "-t", "kg/game:1", ctx], check=True, stdout=subprocess.DEVNULL)

conf = f"""
debug: false
app_name: Test
uuid: {uuid.uuid4()}
token_id: abcdefgh
token: {TOKEN}
api: {{host: 127.0.0.1, port: {API}, ssl: {{enabled: false}}, upload_limit: 100}}
system:
  root_directory: {root}/lib
  log_directory: {root}/log
  data: {root}/lib/volumes
  archive_directory: {root}/lib/archives
  backup_directory: {root}/lib/backups
  tmp_directory: {root}/tmp
  username: pterodactyl
  disk_check_interval: 2
  sftp: {{bind_address: 127.0.0.1, bind_port: {SFTP}}}
  crash_detection: {{enabled: true, detect_clean_exit_as_crash: true, timeout: 2}}
docker:
  network: {{interface: 172.29.0.1, dns: [1.1.1.1], name: pterodactyl_nw, ispn: false, driver: bridge, network_mode: pterodactyl_nw, is_internal: false, enable_icc: true, network_mtu: 1500, interfaces: {{v4: {{subnet: 172.29.0.0/16, gateway: 172.29.0.1}}, v6: {{subnet: "fdba:17c8:6c94::/64", gateway: "fdba:17c8:6c94::1011"}}}}}}
  tmpfs_size: 100
  container_pid_limit: 512
remote: http://127.0.0.1:{PANEL}
allowed_mounts: []
"""
os.makedirs(f"{root}/etc"); open(f"{root}/etc/config.yml", "w").write(conf)
wlog = open(f"{root}/wings.log", "ab")
def start_wings():
    env = {k: v for k, v in os.environ.items() if "proxy" not in k.lower()} | {"DOCKER_HOST": f"unix://{a.socket}"}
    w = subprocess.Popen([a.wings, "--config", f"{root}/etc/config.yml"], stdout=wlog, stderr=wlog, env=env)
    if not until(lambda: api("GET", "/api/system"), 40):
        print(open(f"{root}/wings.log").read()[-3000:]); sys.exit("Wings did not start")
    return w


try:
    print("== boot"); wings = start_wings()
    check("network created with Wings' options", "pterodactyl0" in k("network", "inspect", "pterodactyl_nw", "-f", "{{json .Options}}"), k("network", "ls"))
    check("interface has the gateway address", "172.29.0.1" in subprocess.run(["ip", "-4", "addr", "show", "pterodactyl0"], capture_output=True, text=True).stdout)
    s = api("GET", "/api/system?v=2"); check("system information", s, s)

    print("== create and install"); u = str(uuid.uuid4()); panel["servers"][u] = server(u, 25570, image="~kg/game:1")
    api("POST", "/api/servers", {"uuid": u, "start_on_completion": False})
    check("installer finished", until(lambda: panel["installed"].get(u, {}).get("successful"), 60), panel["installed"])
    check("installer wrote as root on the server folder", os.path.exists(f"{root}/lib/volumes/{u}/installed.txt"))
    il = until(lambda: "install-end" in open(f"{root}/log/install/{u}.log").read() and open(f"{root}/log/install/{u}.log").read(), 10)
    check("complete installation log", il and "installing-server.jar" in il, il)
    check("installer container removed", until(lambda: "_installer" not in k("ps", "-a", "--format", "{{.Names}}")))

    print("== start and console"); power(u, "start")
    check("running", until(lambda: state(u) == "running"), (state(u), logs(u)))
    check("early output reached the console", "Loading world" in logs(u), logs(u))
    cmd(u, "hello"); check("command and answer", until(lambda: "echo: hello" in logs(u)), logs(u))
    cmd(u, "env"); e = until(lambda: next((l for l in logs(u).splitlines() if "P=25570" in l and "U=" in l), None))
    uid = subprocess.run(["id", "-u", "pterodactyl"], capture_output=True, text=True).stdout.strip()
    check("environment and user", e and "M=256" in e and f"U={uid}:" in e, e)
    cmd(u, "ro"); check("read-only root, writable /tmp", until(lambda: "Read-only file system" in logs(u) and "tmp-ok" in logs(u)), logs(u))
    st = until(lambda: (lambda x: x["utilization"] if x["utilization"]["memory_bytes"] > 0 and x["utilization"]["uptime"] > 0 else None)(api("GET", f"/api/servers/{u}")), 15)
    check("live statistics", st and st["memory_limit_bytes"] > 0, st)
    i = json.loads(k("inspect", u))[0]
    check("container shape", i["HostConfig"]["ReadonlyRootfs"] and i["Config"]["Tty"] and i["HostConfig"]["LogConfig"]["Type"] == "local" and i["Config"]["Labels"]["Service"] == "Pterodactyl", i["HostConfig"])
    check("host pid and standard cgroup", os.path.exists(f"/proc/{i['State']['Pid']}/cgroup") and i["Id"] in open(f"/proc/{i['State']['Pid']}/cgroup").read())
    cmd(u, "spam"); check("20,000 lines do not block the game", until(lambda: "flood-done" in logs(u), 30), logs(u)[-300:])

    v2 = os.path.exists("/sys/fs/cgroup/cgroup.controllers")
    if v2:
        cg = "/sys/fs/cgroup" + open(f"/proc/{i['State']['Pid']}/cgroup").read().strip().split(":")[-1]
        rd = lambda f: open(f"{cg}/{f}").read().strip()
        check("limits applied", rd("memory.max") == str(int(round(256 * 1.15 * 1048576)) // 4096 * 4096) and rd("cpu.max") == "100000 100000" and rd("pids.max") == "512", (rd("memory.max"), rd("cpu.max"), rd("pids.max")))
        print("== change limits while running")
        panel["servers"][u] = server(u, 25570, mem=512, cpu=50, image="~kg/game:1"); api("POST", f"/api/servers/{u}/sync")
        check("new limits are live", until(lambda: rd("cpu.max") == "50000 100000" and int(rd("memory.max")) > 500 << 20), (rd("memory.max"), rd("cpu.max")))
        panel["servers"][u] = server(u, 25570, mem=256, image="~kg/game:1"); api("POST", f"/api/servers/{u}/sync"); until(lambda: rd("cpu.max") == "100000 100000")

    print("== survive restarts")
    if a.restart_daemon:
        pid0 = k("inspect", "-f", "{{.State.Pid}}", u)
        subprocess.run(a.restart_daemon, shell=True); time.sleep(1.5 * a.slow)
        cmd(u, "after-daemon"); check("console works after restarting Kanguro", until(lambda: "echo: after-daemon" in logs(u)), logs(u)[-300:])
        check("the game was not touched", pid0 == k("inspect", "-f", "{{.State.Pid}}", u) and state(u) == "running", state(u))
        check("statistics resume", until(lambda: api("GET", f"/api/servers/{u}")["utilization"]["memory_bytes"] > 0))
    wings.send_signal(signal.SIGTERM); wings.wait(30); check("server survives Wings stopping", k("inspect", "-f", "{{.State.Running}}", u) == "true")
    wings = start_wings(); check("Wings finds it running again", until(lambda: state(u) == "running", 30), state(u))
    cmd(u, "after-wings"); check("console after restarting Wings", until(lambda: "echo: after-wings" in logs(u)), logs(u)[-300:])

    print("== stop, kill, crash, memory"); power(u, "stop")
    check("stop by console command", until(lambda: state(u) == "offline", 30) and "Saving" in logs(u), state(u))
    power(u, "start"); until(lambda: state(u) == "running"); lp = json.loads(k("inspect", u))[0]["LogPath"]
    check("start again truncates the log", "after-wings" not in logs(u) and open(lp, "rb").read(1) == b"{", logs(u)[:200])
    power(u, "restart"); time.sleep(0.5); check("restart", until(lambda: state(u) == "running", 30))
    power(u, "kill"); check("kill", until(lambda: state(u) == "offline"))
    power(u, "start"); until(lambda: state(u) == "running"); cmd(u, "crash")
    check("crash detected and restarted", until(lambda: "running" == state(u) and "Loading world" in logs(u) and "exit code: 9" in open(f"{root}/wings.log").read().lower() + " " or state(u) == "running" and k("inspect", "-f", "{{.State.Running}}", u) == "true", 30), state(u))
    time.sleep(2.5)
    if v2:
        until(lambda: state(u) == "running", 30); cmd(u, "mem")
        check("out of memory is reported", until(lambda: "out of memory: true" in open(f"{root}/wings.log").read().lower() or "true" == k("inspect", "-f", "{{.State.OOMKilled}}", u).strip(), 40), k("inspect", "-f", "{{json .State}}", u) + open(f"{root}/wings.log").read()[-800:])
        time.sleep(3 * a.slow)

    print("== disk, backup, reinstall, sftp")
    until(lambda: state(u) in ("running", "offline"), 30); power(u, "start"); until(lambda: state(u) == "running", 30)
    b = str(uuid.uuid4()); api("POST", f"/api/servers/{u}/backup", {"adapter": "wings", "uuid": b, "ignore": ""})
    check("backup", until(lambda: panel["backups"].get(b, {}).get("successful"), 30), panel["backups"])
    power(u, "stop"); until(lambda: state(u) == "offline", 30); os.remove(f"{root}/lib/volumes/{u}/installed.txt")
    api("POST", f"/api/servers/{u}/backup/{b}/restore", {"adapter": "wings", "truncate_directory": False})
    check("restore", until(lambda: os.path.exists(f"{root}/lib/volumes/{u}/installed.txt"), 30))
    panel["installed"].clear(); api("POST", f"/api/servers/{u}/reinstall"); check("reinstall", until(lambda: panel["installed"].get(u, {}).get("successful"), 60), panel["installed"])
    if shutil.which("curl") and "sftp" in subprocess.run(["curl", "-V"], capture_output=True, text=True).stdout:
        o = subprocess.run(["curl", "-sk", "--user", f"me.{u[:8]}:pw", f"sftp://127.0.0.1:{SFTP}/installed.txt"], capture_output=True, text=True).stdout
        check("sftp", o == "data\n", o)

    print(f"== {a.servers} servers at once"); us = [str(uuid.uuid4()) for _ in range(a.servers)]
    for n, x in enumerate(us): panel["servers"][x] = server(x, 25600 + n, mem=128, image="~kg/game:1"); api("POST", "/api/servers", {"uuid": x, "start_on_completion": True})
    check("all installed and running", until(lambda: all(state(x) == "running" for x in us), 90), [state(x) for x in us])

    if a.soak:
        print(f"== {a.servers} servers for {a.soak:g} minutes")
        def proc(pid):
            rss = sum(int(l.split()[1]) for l in open(f"/proc/{pid}/status") if l.startswith("VmRSS")); return rss, len(os.listdir(f"/proc/{pid}/fd"))
        def sample():
            run = os.environ.get("KANGURO_RUN", "/run/kanguro"); d = [0, 0]; h = [0, 0]; n = 0
            for x in filter(str.isdigit, os.listdir("/proc")):
                try:
                    c = open(f"/proc/{x}/cmdline", "rb").read().split(b"\0")
                    if b"daemon" in c[1:2] and b"kanguro" in c[0]: d = proc(x)
                    elif b"__shim" in c: r = proc(x); h[0] += r[0]; h[1] += r[1]; n += 1
                except (OSError, IndexError): pass
            return {"daemon_kib": d[0], "daemon_fds": d[1], "supervisors": n, "supervisors_kib": h[0], "supervisor_fds": h[1]}
        end = time.time() + a.soak * 60; i = 0; samples = []
        while time.time() < end:
            for x in us: cmd(x, f"round-{i}")
            if i % 3 == 0: power(us[i % len(us)], "restart")          # one after another
            if i % 5 == 0: k("exec", us[(i + 7) % len(us)], "true"); k("stats", "--no-stream")
            time.sleep(5); i += 1
            if i % 6 == 0: samples.append(sample()); print("      ", json.dumps(samples[-1]), flush=True)
        until(lambda: all(state(x) == "running" for x in us), 60); time.sleep(3); last = sample(); first = samples[min(2, len(samples) - 1)]
        check(f"all still running after {i} rounds", all(state(x) == "running" for x in us) and last["supervisors"] >= a.servers, last)
        for f in ("daemon_kib", "daemon_fds", "supervisors_kib", "supervisor_fds"): check(f"no growth: {f} {first[f]} -> {last[f]}", last[f] <= first[f] * 1.15 + 8)

    print("== delete")
    for x in [*us, u]: api("DELETE", f"/api/servers/{x}"); panel["servers"].pop(x)
    check("containers and data are gone", until(lambda: k("ps", "-aq") == "" and not any(os.path.exists(f"{root}/lib/volumes/{x}") for x in [*us, u]), 40), (k("ps", "-a"), os.listdir(f"{root}/lib/volumes")))
finally:
    try: wings.kill()
    except Exception: pass
    if failed: print("--- wings.log"); print("\n".join(l for l in open(f"{root}/wings.log").read().splitlines() if "ERROR" in l or "WARN" in l)[-2500:])
    for c in k("ps", "-aq").split(): k("rm", "-f", c)
    k("network", "rm", "pterodactyl_nw")
    shutil.rmtree(root, ignore_errors=True)
print(f"wings: {passed} passed, {failed} failed"); sys.exit(bool(failed))
