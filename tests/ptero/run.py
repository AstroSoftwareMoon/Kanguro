#!/usr/bin/env python3
"""End-to-end test with the real Pterodactyl Panel and an unmodified Wings.

Run as root inside a disposable machine, one step at a time:
  run.py setup                 Panel (Compose), user, node, ports; Wings as a systemd service
  run.py create vanilla        create a server from the Panel and wait for its installation
  run.py test vanilla          console, limits, kill, restart, backup, schedule, reinstall...
  run.py state                 state of every server, as the Panel sees it
  run.py delete vanilla
ENGINE=docker|kanguro chooses which command manages the Panel's own containers.
"""
import json, os, re, subprocess, sys, time, urllib.error, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
STATE = "/root/ptero-state.json"
S = json.load(open(STATE)) if os.path.exists(STATE) else {}
SLOW = float(os.environ.get("SLOW", "1"))
ENGINE = os.environ.get("ENGINE", "docker")
IP = os.environ.get("HOST_IP") or subprocess.check_output("ip -4 route get 1 | awk '{print $7; exit}'", shell=True, text=True).strip()
passed = failed = 0
urllib.request.install_opener(urllib.request.build_opener(urllib.request.ProxyHandler({})))

KINDS = {
    "vanilla": ("Vanilla Minecraft", "ghcr.io/pterodactyl/yolks:java_21", {"SERVER_JARFILE": "server.jar", "VANILLA_VERSION": "1.21.8"}, 1600, 25565),
    "fabric": ("Fabric", "ghcr.io/pterodactyl/yolks:java_21", {"SERVER_JARFILE": "server.jar", "MC_VERSION": "1.21.8", "FABRIC_VERSION": "latest", "LOADER_VERSION": "latest"}, 1800, 25566),
    "node": ("Node.js generic", "ghcr.io/parkervcp/yolks:nodejs_22", {"MAIN_FILE": "index.js", "USER_UPLOAD": "1", "AUTO_UPDATE": "0"}, 256, 25570),
    "python": ("Python generic", "ghcr.io/parkervcp/yolks:python_3.12", {"PY_FILE": "app.py", "USER_UPLOAD": "1", "AUTO_UPDATE": "0", "REQUIREMENTS_FILE": "requirements.txt"}, 128, 25571),
}

def check(name, ok, detail=""):
    global passed, failed
    if ok: passed += 1; print("  ok  ", name, flush=True)
    else: failed += 1; print("  FAIL", name, "|", str(detail)[-600:], flush=True)
    return ok
def sh(c, **k): return subprocess.run(c, shell=True, text=True, capture_output=True, **k)
def until(f, seconds=30, every=0.5):
    end = time.time() + seconds * SLOW
    while True:
        try:
            r = f()
            if r: return r
        except Exception as e: r = None; print('  ..  ', str(e)[:300], flush=True) if 'VERBOSE' in os.environ else None
        if time.time() > end: return r
        time.sleep(every)
def call(method, url, token, body=None, raw=False):
    data = None if body is None else body.encode() if isinstance(body, str) else json.dumps(body).encode()
    r = urllib.request.Request(url, data, {"Authorization": f"Bearer {token}", "Accept": "application/json", "Content-Type": "text/plain" if isinstance(body, str) else "application/json"}, method=method)
    for n in range(6):
        try:
            with urllib.request.urlopen(r, timeout=60 * SLOW) as x: b = x.read()
            return b.decode(errors="replace") if raw else json.loads(b or b"{}")
        except urllib.error.HTTPError as e:
            if e.code == 429: time.sleep(20); continue
            raise RuntimeError(f"{method} {url}: {e.code} {e.read()[:500]}") from None
def app(m, p, b=None): return call(m, f"http://{IP}:8000/api/application{p}", S["app"], b)
def cli(m, p, b=None, raw=False): return call(m, f"http://{IP}:8000/api/client{p}", S["client"], b, raw)
def wings(m, p, b=None): return call(m, f"http://{IP}:8080/api{p}", S["token"], b)
def srv(k): return S["servers"][k]
def sid(k): return srv(k)["identifier"]
def state(k): return cli("GET", f"/servers/{sid(k)}/resources")["attributes"]["current_state"]
def usage(k): return cli("GET", f"/servers/{sid(k)}/resources")["attributes"]["resources"]
def power(k, s): cli("POST", f"/servers/{sid(k)}/power", {"signal": s})
def cmd(k, c): cli("POST", f"/servers/{sid(k)}/command", {"command": c})
def logs(k): return "\n".join(wings("GET", f"/servers/{srv(k)['uuid']}/logs?size=100").get("data") or [])
def write(k, f, t): cli("POST", f"/servers/{sid(k)}/files/write?file={f}", t)
def read(k, f): return cli("GET", f"/servers/{sid(k)}/files/contents?file={f}", raw=True)
def save(): json.dump(S, open(STATE, "w"))

def setup():
    os.environ["HOST_IP"] = IP
    r = sh(f"cd {HERE} && {ENGINE} compose up -d"); check("panel containers", r.returncode == 0, r.stderr)
    ready = lambda: sh(f"{ENGINE} exec panel-panel-1 ls /app/storage/ready").returncode == 0
    if not check("panel migrated and ready", until(ready, 120, 3), sh(f"{ENGINE} logs --tail 20 panel-panel-1").stdout): return
    r = sh(f"{ENGINE} exec panel-panel-1 php /provision/provision.php {IP}")
    try: S.update(json.loads(r.stdout.strip().splitlines()[-1]))
    except Exception: return check("provision", False, r.stdout + r.stderr)
    S.setdefault("servers", {}); S["token"] = re.search(r"^token: (\S+)", S["config"], re.M).group(1).strip("'\""); save()
    check("panel API", app("GET", "/nodes")["data"][0]["attributes"]["fqdn"] == IP)
    os.makedirs("/etc/pterodactyl", exist_ok=True); open("/etc/pterodactyl/config.yml", "w").write(S["config"])
    # The unit of the official documentation, unchanged.
    open("/etc/systemd/system/wings.service", "w").write("""[Unit]
Description=Pterodactyl Wings Daemon
After=docker.service
Requires=docker.service
PartOf=docker.service

[Service]
User=root
WorkingDirectory=/etc/pterodactyl
LimitNOFILE=4096
PIDFile=/var/run/wings/daemon.pid
ExecStart=/usr/local/bin/wings
Restart=on-failure
StartLimitInterval=180
StartLimitBurst=30
RestartSec=5s

[Install]
WantedBy=multi-user.target
""")
    sh("systemctl daemon-reload; systemctl enable --now wings")
    check("wings connected", until(lambda: wings("GET", "/system").get("version"), 60), sh("journalctl -u wings -n 30 --no-pager").stdout)

def post_server(k):
    egg, image, env, mem, port = KINDS[k]
    return app("POST", "/servers", {"name": k, "user": S["user"], "egg": S["eggs"][egg], "docker_image": image, "environment": env,
        "startup": app("GET", f"/nests/1/eggs/{S['eggs'][egg]}")["attributes"]["startup"],
        "limits": {"memory": mem, "swap": 0, "disk": 3000, "io": 500, "cpu": 0}, "feature_limits": {"databases": 0, "backups": 5, "allocations": 1},
        "allocation": {"default": S["ports"][str(port)]}, "skip_scripts": False, "start_on_completion": False})

def create(k):
    egg, image, env, mem, port = KINDS[k]
    egg, image, env, mem, port = KINDS[k]
    # On an emulated machine the Panel and Wings time out on each other now and then;
    # the Panel deletes the server it could not create, so trying again is safe.
    r = until(lambda: post_server(k), 120, 10)
    if not check(f"{k}: created from the Panel", r): return
    a = r["attributes"]; S["servers"][k] = {"id": a["id"], "uuid": a["uuid"], "identifier": a["identifier"]}; save()
    done = until(lambda: app("GET", f"/servers/{a['id']}")["attributes"]["status"] != "installing", 150, 2)
    st = app("GET", f"/servers/{a['id']}")["attributes"]["status"]
    log = f"/var/log/pterodactyl/install/{a['uuid']}.log"
    check(f"{k}: installed by the Panel", done and st is None, (st, open(log).read()[-600:] if os.path.exists(log) else ""))
    files(k)

def files(k):
    egg, image, env, mem, port = KINDS[k]
    if k in ("vanilla", "fabric"):
        write(k, "eula.txt", "eula=true\n")
        write(k, "server.properties", "online-mode=false\nview-distance=2\nsimulation-distance=2\nlevel-type=minecraft\\:flat\ngenerate-structures=false\nspawn-monsters=false\nspawn-animals=false\nmax-tick-time=-1\nsync-chunk-writes=false\n")
    # These community eggs are shell scripts for the entrypoint of another image family;
    # with Pterodactyl's own entrypoint the startup command has to be a plain command.
    simple = {"node": "/usr/local/bin/node /home/container/{{MAIN_FILE}}", "python": "/usr/bin/python3 -u /home/container/{{PY_FILE}}"}
    if k in simple: app("PATCH", f"/servers/{srv(k)['id']}/startup", {"startup": simple[k], "environment": env, "egg": S["eggs"][egg], "image": image, "skip_scripts": False})
    if k == "node":
        write(k, "index.js", "console.log('node ready');require('http').createServer((q,r)=>r.end('node '+process.version)).listen(process.env.SERVER_PORT,'0.0.0.0');process.stdin.on('data',d=>console.log('got '+d));process.on('SIGINT',()=>{console.log('bye');process.exit(0)})\n")
    if k == "python":
        write(k, "app.py", "import http.server,os\nprint('python ready',flush=True)\nhttp.server.HTTPServer(('',int(os.environ['SERVER_PORT'])),http.server.SimpleHTTPRequestHandler).serve_forever()\n")

def ready(k):
    if k in ("vanilla", "fabric"): return state(k) == "running"
    return f"{k} ready" in logs(k)
def start(k, name="starts"):
    t = time.time(); power(k, "start"); r = until(lambda: ready(k), 200, 2); check(f"{k}: {name} ({time.time() - t:.0f} s)", r, logs(k) if not r else ""); return r

def mc_status(port):
    """Server list ping, as a Minecraft client does it."""
    import socket, struct
    s = socket.create_connection((IP, port), 20 * SLOW); h = IP.encode()
    p = b"\x00\x00" + bytes([len(h)]) + h + struct.pack(">H", port) + b"\x01"; s.sendall(bytes([len(p)]) + p + b"\x01\x00"); b = b""
    while b.count(b"{") == 0 or b.count(b"{") != b.count(b"}"):
        d = s.recv(4096)
        if not d: raise RuntimeError("closed")
        b += d
    return json.loads(b[b.index(b"{"):])
def bedrock_status(port):
    """Unconnected ping over UDP, as a Bedrock client does it."""
    import socket, struct
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(10)
    s.sendto(b"\x01" + struct.pack(">Q", 1) + bytes.fromhex("00ffff00fefefefefdfdfdfd12345678") + struct.pack(">Q", 2), (IP, port)); return s.recvfrom(2048)[0][35:].decode(errors="replace")

def answers(k):
    port = KINDS[k][4]
    if k in ("vanilla", "fabric"): return mc_status(port)["version"]["name"]
    return urllib.request.urlopen(f"http://{IP}:{port}/", timeout=10 * SLOW).read().decode()

def test(k):
    engine = sh("systemctl show wings -p Environment").stdout
    print(f"== {k} on", "Kanguro" if "kanguro.sock" in engine else "Docker")
    if not ready(k) and not start(k): return
    check(f"{k}: answers on its port", until(lambda: answers(k), 30), "")
    u = usage(k); check(f"{k}: statistics in the Panel", u["memory_bytes"] > 1e6 and "network_rx_bytes" in u, u)
    if k in ("vanilla", "fabric"):
        cmd(k, "say hello from the panel"); check("console command and answer", until(lambda: "hello from the panel" in logs(k), 40), logs(k))
    if k == "node":
        cmd(k, "ping"); check("console input", until(lambda: "got ping" in logs(k), 20), logs(k))
    if k == "fabric": check("Geyser answers Bedrock clients over UDP", until(lambda: "MCPE" in bedrock_status(19132), 40), logs(k)); return
    if k != "vanilla":
        power(k, "stop"); check(f"{k}: stops", until(lambda: state(k) == "offline", 30), state(k)); return start(k, "starts again")
    r = app("PATCH", f"/servers/{srv(k)['id']}/build", {"allocation": S["ports"]["25565"], "memory": 1500, "swap": 0, "disk": 3000, "io": 500, "cpu": 150, "feature_limits": {"databases": 0, "backups": 5, "allocations": 1}})
    check("limits changed while running", r["attributes"]["limits"]["cpu"] == 150 and state(k) == "running")
    power(k, "restart"); time.sleep(3); check("restart", until(lambda: ready(k), 250, 2), logs(k))
    get = lambda: next(x["attributes"] for x in cli("GET", f"/servers/{sid(k)}/backups")["data"] if x["attributes"]["uuid"] == b)
    for _ in range(3):
        # Wings gives up if the game writes a file while it is being archived.
        b = cli("POST", f"/servers/{sid(k)}/backups", {"name": "b1"})["attributes"]["uuid"]; until(lambda: get()["completed_at"], 60, 2)
        if get()["is_successful"]: break
        time.sleep(10 * SLOW)
    check("backup", get()["is_successful"], get())
    s = cli("POST", f"/servers/{sid(k)}/schedules", {"name": "s", "minute": "0", "hour": "0", "day_of_week": "*", "day_of_month": "*", "month": "*", "is_active": True})["attributes"]["id"]
    cli("POST", f"/servers/{sid(k)}/schedules/{s}/tasks", {"action": "command", "payload": "say from a schedule", "time_offset": 0})
    cli("POST", f"/servers/{sid(k)}/schedules/{s}/execute", {}); check("scheduled task", until(lambda: "from a schedule" in logs(k), 60, 2), logs(k))
    write(k, "marker.txt", "new"); power(k, "kill"); check("kill", until(lambda: state(k) == "offline", 30), state(k))
    cli("POST", f"/servers/{sid(k)}/backups/{b}/restore", {"truncate": True})
    check("restore a backup", until(lambda: app("GET", f"/servers/{srv(k)['id']}")["attributes"]["status"] is None and not os.path.exists(f"/var/lib/pterodactyl/volumes/{srv(k)['uuid']}/marker.txt"), 90, 2))
    reinstall(k)
    start(k, "starts after reinstalling")

def geyser(k="fabric"):
    """Mods from /root/mods, and a second port of the Panel for Bedrock (UDP)."""
    u = f"/var/lib/pterodactyl/volumes/{srv(k)['uuid']}"
    sh(f"mkdir -p {u}/mods && cp /root/mods/*.jar {u}/mods/ && chown -R pterodactyl:pterodactyl {u}/mods")
    app("PATCH", f"/servers/{srv(k)['id']}/build", {"allocation": S["ports"]["25566"], "memory": 1800, "swap": 0, "disk": 3000, "io": 500, "cpu": 0, "add_allocations": [S["ports"]["19132"]], "feature_limits": {"databases": 0, "backups": 5, "allocations": 2}})
    check("second port assigned from the Panel", len(app("GET", f"/servers/{srv(k)['id']}?include=allocations")["attributes"]["relationships"]["allocations"]["data"]) == 2)

def reinstall(k):
    cli("POST", f"/servers/{sid(k)}/settings/reinstall", {}); time.sleep(3)
    check(f"{k}: reinstalled from the Panel", until(lambda: app("GET", f"/servers/{srv(k)['id']}")["attributes"]["status"] is None, 150, 2))

def sync():
    S["servers"] = {}
    for x in app("GET", "/servers")["data"]:
        x = x["attributes"]; S["servers"][x["name"]] = {"id": x["id"], "uuid": x["uuid"], "identifier": x["identifier"]}; print(x["name"], x["uuid"], x["status"])
    save()

def delete(k):
    app("DELETE", f"/servers/{srv(k)['id']}"); u = S["servers"].pop(k)["uuid"]; save()
    check(f"{k}: deleted", until(lambda: not os.path.exists(f"/var/lib/pterodactyl/volumes/{u}"), 30))

c, a = sys.argv[1], sys.argv[2:]
if c == "setup": setup()
elif c == "sync": sync()
elif c == "state":
    for k in S["servers"]: print(k, state(k), KINDS[k][4])
elif c == "logs": print(logs(a[0]))
elif c == "check":
    for k in a or S["servers"]:
        check(f"{k}: running and answering", until(lambda: state(k) in ("running", "starting") and answers(k), 250, 2), state(k))
elif c in ("create", "files", "test", "start", "delete", "power", "cmd", "geyser", "reinstall"):
    if c in ("power", "cmd"): globals()[c](*a)
    else:
        for k in a: globals()[c](k)
print(f"{passed} passed, {failed} failed"); sys.exit(failed > 0)
