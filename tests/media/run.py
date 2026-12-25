#!/usr/bin/env python3
"""Media server test: real images, set up on Docker, moved with `kanguro switch`,
checked, and moved back. Run as root on a disposable machine:

  DOCKER_HOST=unix:///path/of/a/test/docker.sock run.py [--keep]

Everything lives in a temporary folder and in its own Kanguro data folder.
"""
import hashlib, json, os, re, shutil, socket, subprocess, sys, tempfile, time, urllib.error, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
K = os.environ.get("KANGURO_BIN", os.path.join(HERE, "../../target/debug/kanguro"))
if not os.environ.get("DOCKER_HOST"): sys.exit("set DOCKER_HOST to a Docker made for tests: every container in it is moved")
os.environ.setdefault("KANGURO_ROOT", "/tmp/kanguro-media"); os.environ.setdefault("KANGURO_RUN", "/run/kanguro-media")
os.environ.update(KANGURO_LANG="en", NO_COLOR="1")
D = tempfile.mkdtemp(prefix="media-"); os.chmod(D, 0o755)
passed = failed = 0
urllib.request.install_opener(urllib.request.build_opener(urllib.request.ProxyHandler({})))

def check(name, ok, detail=""):
    global passed, failed
    if ok: passed += 1; print("  ok  ", name, flush=True)
    else: failed += 1; print("  FAIL", name, "|", str(detail)[-500:], flush=True)
    return ok
def sh(*a, **k):
    r = subprocess.run(a[0] if len(a) == 1 else a, shell=len(a) == 1, text=True, capture_output=True, stdin=subprocess.DEVNULL, **k); return r.stdout.strip() if r.returncode == 0 else f"!{r.returncode} {r.stdout}{r.stderr}"
def docker(*a): return sh("docker", *a)
def kg(*a): return sh(K, *a)
def until(f, s=30):
    end = time.time() + s
    while True:
        try: r = f()
        except Exception: r = None
        if r or time.time() > end: return r
        time.sleep(0.3)
def jf(m, p, body=None, tok=None, raw=False):
    auth = 'MediaBrowser Client="t", Device="t", DeviceId="t", Version="1"' + (f', Token="{tok}"' if tok else "")
    r = urllib.request.Request("http://127.0.0.1:18096" + p, json.dumps(body).encode() if body is not None else (b"" if m == "POST" else None), {"Authorization": auth, "Content-Type": "application/json"}, method=m)
    with urllib.request.urlopen(r, timeout=30) as x: b = x.read()
    return b if raw else json.loads(b or b"null")

def setup():
    print("== on Docker")
    m = f"{D}/media/Movies/Joey (2020)"; os.makedirs(m)
    sh(f"ffmpeg -v error -f lavfi -i testsrc2=s=1280x720:r=24:d=60 -f lavfi -i sine=440:d=60 -c:v libx264 -preset ultrafast -c:a aac -shortest '{m}/Joey (2020).mkv'")
    os.makedirs(f"{D}/data/downloads"); os.makedirs(f"{D}/data/library"); sh(f"chown -R 1000:1000 {D}/data {D}/media")
    docker("run", "-d", "--name", "jellyfin", "--user", "1000:1000", "-p", "127.0.0.1:18096:8096", "-v", "jf-config:/config", "-v", "jf-cache:/cache", "-v", f"{D}/media:/media:ro", "--restart", "unless-stopped", "jellyfin/jellyfin")
    # The web interface on loopback only; the client's ports open.
    docker("run", "-d", "--name", "amule", "-e", "PUID=1000", "-e", "PGID=1000", "-e", "GUI_PWD=gui-pass", "-e", "WEBUI_PWD=web-pass", "-p", "127.0.0.1:14711:4711", "-p", "127.0.0.1:14712:4712", "-p", "14662:4662", "-p", "14665:4665/udp", "-p", "14672:4672/udp",
        "-v", "amule-config:/home/amule/.aMule", "-v", f"{D}/data/downloads:/incoming", "-v", "amule-temp:/temp", "--ulimit", "nofile=16384:16384", "--restart", "unless-stopped", "ngosang/amule")
    docker("run", "-d", "--name", "qbit", "-e", "PUID=1000", "-e", "PGID=1000", "-e", "UMASK=002", "-e", "TZ=Europe/Madrid", "-e", "WEBUI_PORT=18080", "-p", "127.0.0.1:18080:18080", "-v", "qbit:/config", "-v", f"{D}/data:/data", "linuxserver/qbittorrent")
    docker("run", "-d", "--name", "sonarr", "-e", "PUID=1000", "-e", "PGID=1000", "-e", "TZ=Europe/Madrid", "-p", "127.0.0.1:18989:8989", "-v", "sonarr:/config", "-v", f"{D}/data:/data", "linuxserver/sonarr")
    # A stand-in for a VPN: a tunnel device that owns the only way out.
    docker("run", "-d", "--name", "vpn", "--cap-add", "NET_ADMIN", "--device", "/dev/net/tun", "busybox", "sh", "-c", "ip link show tun0 2>/dev/null; echo up; trap 'exit 0' TERM; while :; do sleep 1; done")
    docker("run", "-d", "--name", "behind", "--network", "container:vpn", "busybox", "sleep", "100000")
    docker("run", "-d", "--name", "jf-host", "--network", "host", "-e", "JELLYFIN_PublishedServerUrl=http://media", "-v", "jfh:/config", "jellyfin/jellyfin", "--webdir", "/jellyfin/jellyfin-web")
    if not check("jellyfin answers", until(lambda: jf("GET", "/System/Info/Public")["Version"], 60), docker("logs", "jellyfin")): return
    until(lambda: jf("GET", "/Startup/User") is not None, 60)
    jf("POST", "/Startup/Configuration", {"UICulture": "es", "MetadataCountryCode": "ES", "PreferredMetadataLanguage": "es"})
    jf("POST", "/Startup/User", {"Name": "joey", "Password": "secret-pass"}); jf("POST", "/Startup/Complete")
    t = login(); jf("POST", "/Library/VirtualFolders?name=Movies&collectionType=movies&paths=/media/Movies&refreshLibrary=true", {"LibraryOptions": {"EnableRealtimeMonitor": True, "EnableInternetProviders": False}}, t["AccessToken"])
    jf("POST", "/Library/Refresh", tok=t["AccessToken"]); it = until(lambda: movies(t), 60)
    if check("library scanned", it and it[0]["Name"].startswith("Joey"), it):
        jf("POST", f"/UserItems/{it[0]['Id']}/UserData?userId={t['User']['Id']}", {"PlaybackPositionTicks": 200000000, "PlayCount": 3, "IsFavorite": True}, t["AccessToken"])
    check("amule answers", until(lambda: "eD2k" in amule("docker", "status"), 60), docker("logs", "--tail", "20", "amule"))
    amule("docker", "add ed2k://|file|kanguro-test.bin|734003200|31D6CFE0D16AE931B73C59D7E0C089C0|/")
    check("a download in progress", until(lambda: "kanguro-test" in amule("docker", "show dl"), 20), amule("docker", "show dl"))
    check("qbittorrent and sonarr answer", until(lambda: http(18080) and http(18989), 60))

def login(): return jf("POST", "/Users/AuthenticateByName", {"Username": "joey", "Pw": "secret-pass"})
def movies(t): return jf("GET", f"/Items?userId={t['User']['Id']}&recursive=true&includeItemTypes=Movie&fields=Path", tok=t["AccessToken"])["Items"]
def amule(e, c):
    run = docker if e == "docker" else kg
    return run("exec", "amule", "amulecmd", "-h", "127.0.0.1", "-p", "4712", "-P", "gui-pass", "-c", c)
def http(p):
    try: return urllib.request.urlopen(f"http://127.0.0.1:{p}/", timeout=5).status
    except urllib.error.HTTPError as e: return e.code
def identity(e):
    run = docker if e == "docker" else kg
    return run("exec", "amule", "sh", "-c", "cd /home/amule/.aMule; md5sum cryptkey.dat; head -c 17 preferences.dat | md5sum; ls /temp | sort")
def ext_ip(): return sh("ip -4 route get 1 | sed -n 's/.*src \\([0-9.]*\\).*/\\1/p'")

def verify():
    print("== on Kanguro")
    t = until(login, 60)
    if check("jellyfin: same user and password", t):
        i = movies(t); u = i[0]["UserData"]
        check("jellyfin: library, favourite and progress", i[0]["Name"].startswith("Joey") and u["IsFavorite"] and u["PlaybackPositionTicks"] == 200000000 and u["PlayCount"] == 3, u)
        ps = jf("POST", f"/Items/{i[0]['Id']}/PlaybackInfo?userId={t['User']['Id']}", {"DeviceProfile": {"MaxStreamingBitrate": 800000, "TranscodingProfiles": [{"Container": "ts", "Type": "Video", "VideoCodec": "h264", "AudioCodec": "aac", "Protocol": "hls"}], "DirectPlayProfiles": []}}, t["AccessToken"])
        url = ps["MediaSources"][0]["TranscodingUrl"]; pl = jf("GET", url, raw=True).decode(); sub = [l for l in pl.splitlines() if l and l[0] != "#"][0]
        base = url.rsplit("/", 1)[0]; seg = jf("GET", f"{base}/{sub}", raw=True).decode(); s1 = [l for l in seg.splitlines() if l and l[0] != "#"][0]
        ts = jf("GET", f"{base}/{s1}", raw=True); check("jellyfin: real transcoding (software)", len(ts) > 10000 and ts[0] == 0x47, len(ts))
        lib = f"{D}/media/Movies/Second (2021)"; os.makedirs(lib); shutil.copy(f"{D}/media/Movies/Joey (2020)/Joey (2020).mkv", f"{lib}/Second (2021).mkv")
        check("jellyfin: notices new files by itself", until(lambda: len(movies(t)) == 2, 100), len(movies(t)))
    check("jellyfin: library is read-only", "!" in kg("exec", "jellyfin", "touch", "/media/x"))
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(1); found = []
    def ask():
        s.sendto(b"who is JellyfinServer?", (ext_ip(), 7359)); found.append(s.recvfrom(2048)[0]); return True
    check("jellyfin on the host network: found by discovery (UDP 7359)", until(ask, 40), found)
    check("amule: answers", until(lambda: "eD2k" in amule("kanguro", "status"), 60), amule("kanguro", "status"))
    check("amule: same identity, keys and partial files", identity("kanguro") == ID, (ID, identity("kanguro")))
    check("amule: the download is still there", "kanguro-test" in amule("kanguro", "show dl"), amule("kanguro", "show dl"))
    check("amule: open files limit", kg("exec", "amule", "sh", "-c", "ulimit -n") == "16384")
    L = sh("ss -lntuH"); check("amule: web and remote control stay on loopback", re.search(r"127\.0\.0\.1:14711", L) and not re.search(r"(0\.0\.0\.0|\*|\[::\]):1471[12]\b", L), L)
    c = socket.create_connection((ext_ip(), 14662), 5); check("amule: eD2k port reachable from outside", True); c.close()
    check("amule: Kad and eD2k UDP ports published", re.search(r":14672\b", L) and re.search(r":14665\b", L), L)
    check("qbittorrent and sonarr answer", until(lambda: http(18080) and http(18989), 60))
    check("PUID, PGID and UMASK", kg("exec", "qbit", "s6-setuidgid", "abc", "sh", "-c", "touch /data/downloads/f && stat -c '%u:%g' /data/downloads/f") == "1000:1000")
    check("hard links between downloads and library", kg("exec", "sonarr", "s6-setuidgid", "abc", "sh", "-c", "ln /data/downloads/f /data/library/f && stat -c %h /data/library/f") == "2")
    check("time zone", "CE" in kg("exec", "sonarr", "date"), kg("exec", "sonarr", "date"))
    check("VPN: tunnel device and shared network", kg("exec", "vpn", "sh", "-c", "[ -c /dev/net/tun ] && ip tuntap add tun9 mode tun 2>/dev/null || [ -c /dev/net/tun ]; echo $?") == "0" and kg("exec", "behind", "ip", "addr") == kg("exec", "vpn", "ip", "addr"))
    kg("exec", "vpn", "sh", "-c", "ip route del default"); kg("kill", "vpn"); time.sleep(1)
    r = kg("exec", "behind", "ip", "route"); check("VPN down: no other way out", "default" not in r and "!" in kg("exec", "behind", "ping", "-c1", "-W1", ext_ip() if False else "1.1.1.1"), r)

def cleanup():
    for c in kg("ps", "-aq").split(): kg("rm", "-fv", c)
    for c in docker("ps", "-aq").split(): docker("rm", "-fv", c)
    for v in ("jf-config", "jf-cache", "amule-config", "amule-temp", "qbit", "sonarr", "jfh"): docker("volume", "rm", v); kg("volume", "rm", v)
    shutil.rmtree(D, ignore_errors=True)

try:
    if docker("ps", "-aq"): sys.exit("this Docker already has containers; use an empty one")
    setup(); ID = identity("docker"); check("identity files exist", "cryptkey" in ID and "001.part" in ID, ID)
    print("== switch"); t0 = time.time(); r = subprocess.run([K, "switch", "--yes"], text=True, capture_output=True); print("\n".join("   " + l for l in (r.stdout + r.stderr).splitlines()[-32:]))
    check(f"kanguro switch ({time.time() - t0:.0f} s)", r.returncode == 0)
    verify()
    print("== back to Docker"); r = subprocess.run([K, "switch", "rollback", "--yes", "--with-data"], text=True, capture_output=True); check("rollback", r.returncode == 0, r.stdout + r.stderr)
    t = until(login, 90); check("jellyfin in Docker again, with the new film", t and until(lambda: len(movies(t)) == 2, 30)); check("amule in Docker again, same identity", until(lambda: identity("docker") == ID, 30), identity("docker"))
finally:
    if "--keep" not in sys.argv: cleanup()
print(f"media: {passed} passed, {failed} failed"); sys.exit(failed > 0)
