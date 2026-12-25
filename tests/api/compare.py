#!/usr/bin/env python3
"""Ask Docker and Kanguro the same questions and compare the answers.

  compare.py <docker socket> <kanguro socket> [--verbose]

Compares status codes, content types, error messages and the shape of the JSON (names and
types of every field, recursively). Values that must differ (ids, dates, sizes) are not
compared. Both engines need the image alpine. Fields only Kanguro lacks are listed in KNOWN
with the reason; anything else is a failure.
"""
import http.client, json, re, socket, sys, time

D, K = sys.argv[1], sys.argv[2]; VERBOSE = "--verbose" in sys.argv
class Unix(http.client.HTTPConnection):
    def __init__(s, p): super().__init__("docker"); s.p = p; s.timeout = 60
    def connect(s): s.sock = socket.socket(socket.AF_UNIX); s.sock.settimeout(60); s.sock.connect(s.p)
def call(sock, m, path, body=None, headers=None):
    c = Unix(sock); h = dict(headers or {}); b = None
    if body is not None: b = body if isinstance(body, bytes) else json.dumps(body).encode(); h.setdefault("Content-Type", "application/json")
    c.request(m, path, b, h); r = c.getresponse(); d = r.read(); c.close()
    return r.status, (r.getheader("Content-Type") or "").split(";")[0], d, dict((k.lower(), v) for k, v in r.getheaders())

# Fields that Kanguro does not send, on purpose.
KNOWN = {
    r"info\.(Swarm|Plugins|RegistryConfig|Runtimes|ContainerdCommit|RuncCommit|InitCommit|Containerd|FirewallBackend|DiscoveredDevices|NRI|GenericResources|DefaultAddressPools|CDISpecDirs|Isolation|DriverStatus|SystemStatus|HttpProxy|HttpsProxy|NoProxy|ProductLicense|Warnings|Labels|ClusterStore|ClusterAdvertise).*": "Swarm, plugins and internals of Docker",
    r"version\.(Components|Platform).*": "names of Docker's own components",
    r".*\.GraphDriver\..*": "layout of the storage, private to each engine",
    r".*\.Storage\b.*": "layout of the storage, private to each engine",
    r".*\.ImageManifestDescriptor.*": "containerd image store only",
    r"image\.(Descriptor|Manifests|Identity).*": "containerd image store only",
    r"images\[\]\.(Descriptor|Manifests).*": "containerd image store only",
    r".*\.cpu_usage\.percpu_usage.*": "cgroup v1 only",
    r".*\.memory_stats\.max_usage": "cgroup v1 only",
    r"df\.(BuildCache|Images|Containers|Volumes|ImageUsage|ContainerUsage|VolumeUsage|BuildCacheUsage|LayersSize).*": "depends on what each engine has stored",
}
def shape(v, p, out):
    if isinstance(v, dict):
        out[p] = "object"
        for k, x in v.items(): shape(x, f"{p}.{k}", out)
    elif isinstance(v, list):
        out[p] = "array"
        for x in v[:1]: shape(x, f"{p}[]", out)
    else: out[p] = "null" if v is None else "bool" if isinstance(v, bool) else "number" if isinstance(v, (int, float)) else "string"
ok = bad = 0; known = set()
def result(name, problems):
    global ok, bad
    if problems: bad += 1; print("  FAIL", name); [print("        ", p) for p in problems[:14]]
    else: ok += 1; print("  ok  ", name)
def same(name, m, path, body=None, keys=True, text=True, dyn=(), headers=None):
    """`path` and `body` may be functions of the engine, for ids."""
    f = lambda x, e: x(e) if callable(x) else x
    a = call(D, m, f(path, "d"), f(body, "d"), headers); b = call(K, m, f(path, "k"), f(body, "k"), headers); pr = []
    if a[0] != b[0]: pr.append(f"status {a[0]} != {b[0]}: {a[2][:160]!r} / {b[2][:160]!r}")
    if a[1] != b[1]: pr.append(f"content type {a[1]!r} != {b[1]!r}")
    if keys and a[1] == b[1] == "application/json" and a[0] == b[0]:
        try: x, y = json.loads(a[2]), json.loads(b[2])
        except ValueError: x = y = None
        if a[0] >= 400:
            n = lambda s: re.sub(r"[0-9a-f]{12,64}", "<id>", s.get("message", ""))
            if text and n(x) != n(y): pr.append(f"message {n(x)!r} != {n(y)!r}")
        else:
            sx, sy = {}, {}; shape(x, name, sx); shape(y, name, sy)
            for k, t in sx.items():
                if any(re.fullmatch(r, k) for r in KNOWN) or any(re.search(r, k) for r in dyn): known.add(k); continue
                if k not in sy:
                    if any(k.startswith(o + ".") or k.startswith(o + "[") for o in sx if o not in sy or sy.get(o) == "null") : continue
                    pr.append(f"missing {k} ({t})")
                elif t != sy[k] and "null" not in (t, sy[k]): pr.append(f"{k}: {t} != {sy[k]}")
    result(name, pr); return a, b

V = "/v1.47"; ids = {}
print("== system")
same("ping", "GET", "/_ping"); same("ping HEAD", "HEAD", "/_ping"); same("version", "GET", V + "/version"); same("info", "GET", V + "/info"); same("df", "GET", V + "/system/df")
same("version too new", "GET", "/v9.99/info", text=False); same("unknown page", "GET", V + "/nothing", text=False)
print("== images")
same("images", "GET", V + "/images/json?filters=%7B%22reference%22:%5B%22alpine:latest%22%5D%7D"); same("image", "GET", V + "/images/alpine/json"); same("image history", "GET", V + "/images/alpine/history")
same("no such image", "GET", V + "/images/nothing-here/json"); same("remove no such image", "DELETE", V + "/images/nothing-here"); same("tag no such image", "POST", V + "/images/nothing-here/tag?repo=a&tag=b"); same("tag", "POST", V + "/images/alpine/tag?repo=cmp&tag=1"); same("untag", "DELETE", V + "/images/cmp:1")
print("== containers")
B = {"Image": "alpine", "Cmd": ["sh", "-c", "echo out; echo err >&2; sleep 300"], "Env": ["A=b"], "Labels": {"cmp": "1"}, "ExposedPorts": {"80/tcp": {}}, "Healthcheck": {"Test": ["CMD", "true"], "Interval": 1000000000},
     "HostConfig": {"Memory": 67108864, "PortBindings": {"80/tcp": [{"HostIp": "127.0.0.1", "HostPort": ""}]}, "Binds": ["cmpvol:/data"], "RestartPolicy": {"Name": "on-failure", "MaximumRetryCount": 2}, "Tmpfs": {"/t": "size=1m"}}}
for e, s in (("d", D), ("k", K)): call(s, "DELETE", V + "/containers/cmp1?force=1&v=1")
a, b = same("create", "POST", V + "/containers/create?name=cmp1", B); ids = {"d": json.loads(a[2])["Id"], "k": json.loads(b[2])["Id"]}
same("name in use", "POST", V + "/containers/create?name=cmp1", B); same("create without image", "POST", V + "/containers/create", {"Image": "nothing-here"}); same("create without command", "POST", V + "/containers/create", {}, text=False); same("bad JSON", "POST", V + "/containers/create", b"{", text=False)
same("inspect, created", "GET", V + "/containers/cmp1/json"); same("start", "POST", V + "/containers/cmp1/start"); same("start again", "POST", V + "/containers/cmp1/start"); time.sleep(2.5)
same("inspect, running", "GET", V + "/containers/cmp1/json", dyn=[r"\.Networks\.bridge\.(IPv6Gateway|GlobalIPv6)", r"\.State\.Health\.Log"]); same("list", "GET", V + "/containers/json", dyn=[r"\.HostConfig\.Annotations"])
same("list, filtered", "GET", V + '/containers/json?all=1&filters={"label":["cmp=1"],"status":["running"]}'.replace('"', "%22").replace("{", "%7B").replace("}", "%7D")); same("bad filter", "GET", V + "/containers/json?filters=%7B%22nope%22:%5B%22x%22%5D%7D")
same("list with sizes", "GET", V + "/containers/json?size=1"); same("top", "GET", V + "/containers/cmp1/top"); same("stats", "GET", V + "/containers/cmp1/stats?stream=0", dyn=[r"\.(blkio_stats|storage_stats|num_procs|networks\.)", r"memory_stats\.stats\.", r"\.precpu_stats\."]); same("stats, one shot", "GET", V + "/containers/cmp1/stats?stream=0&one-shot=1", dyn=[r"\.(blkio_stats|storage_stats|networks\.)", r"memory_stats\.stats\."])
a, b = same("logs", "GET", V + "/containers/cmp1/logs?stdout=1&stderr=1", keys=False); result("logs: same bytes", [] if sorted(a[2]) == sorted(b[2]) else [f"{a[2]!r} != {b[2]!r}"])
same("logs without a stream", "GET", V + "/containers/cmp1/logs"); same("changes", "GET", V + "/containers/cmp1/changes"); same("archive, missing file", "GET", V + "/containers/cmp1/archive?path=/nope", text=False)
a, b = same("archive", "GET", V + "/containers/cmp1/archive?path=/etc/hostname", keys=False); result("archive: stat header", [] if ("x-docker-container-path-stat" in a[3]) == ("x-docker-container-path-stat" in b[3]) else ["missing"])
same("update", "POST", V + "/containers/cmp1/update", {"RestartPolicy": {"Name": "no"}}); same("rename", "POST", V + "/containers/cmp1/rename?name=cmp2"); same("rename back", "POST", V + "/containers/cmp2/rename?name=cmp1")
same("prune, bad filter", "POST", V + "/containers/prune?filters=%7B%22nope%22:%5B%22x%22%5D%7D"); same("prune, bad date", "POST", V + "/containers/prune?filters=%7B%22until%22:%5B%22whenever%22%5D%7D", text=False)
print("== exec")
a, b = same("exec create", "POST", V + "/containers/cmp1/exec", {"Cmd": ["echo", "hi"], "AttachStdout": True}); x = {"d": json.loads(a[2])["Id"], "k": json.loads(b[2])["Id"]}
a, b = same("exec start", "POST", lambda e: V + f"/exec/{x[e]}/start", {}, keys=False); result("exec: same bytes", [] if a[2] == b[2] else [f"{a[2]!r} != {b[2]!r}"])
same("exec inspect", "GET", lambda e: V + f"/exec/{x[e]}/json"); same("no such exec", "GET", V + "/exec/nope/json"); same("exec without command", "POST", V + "/containers/cmp1/exec", {})
print("== life cycle")
same("pause", "POST", V + "/containers/cmp1/pause"); same("pause again", "POST", V + "/containers/cmp1/pause"); same("unpause", "POST", V + "/containers/cmp1/unpause"); same("remove running", "DELETE", V + "/containers/cmp1"); same("bad signal", "POST", V + "/containers/cmp1/kill?signal=NOPE", text=False)
same("kill", "POST", V + "/containers/cmp1/kill"); a, b = same("wait", "POST", V + "/containers/cmp1/wait"); result("wait: same code", [] if json.loads(a[2])["StatusCode"] == json.loads(b[2])["StatusCode"] else [a[2], b[2]])
same("kill stopped", "POST", V + "/containers/cmp1/kill"); same("stop stopped", "POST", V + "/containers/cmp1/stop"); same("inspect, exited", "GET", V + "/containers/cmp1/json", dyn=[r"\.State\.Health\.Log"]); same("pause stopped", "POST", V + "/containers/cmp1/pause")
same("exec in stopped", "POST", V + "/containers/cmp1/exec", {"Cmd": ["true"]}); same("remove", "DELETE", V + "/containers/cmp1?v=1"); same("no such container", "GET", V + "/containers/cmp1/json"); same("start no such container", "POST", V + "/containers/cmp1/start")
print("== networks and volumes")
same("networks", "GET", V + "/networks"); same("network bridge", "GET", V + "/networks/bridge", dyn=[r"\.Containers", r"\.Options\."]); call(D, "DELETE", V + "/networks/cmpn"); call(K, "DELETE", V + "/networks/cmpn")
same("network create", "POST", V + "/networks/create", {"Name": "cmpn", "IPAM": {"Config": [{"Subnet": "172.29.77.0/24", "Gateway": "172.29.77.1"}]}}); same("network name in use", "POST", V + "/networks/create", {"Name": "cmpn"}); same("network inspect", "GET", V + "/networks/cmpn"); same("network remove", "DELETE", V + "/networks/cmpn"); same("no such network", "GET", V + "/networks/cmpn"); same("remove predefined", "DELETE", V + "/networks/bridge")
same("volume create", "POST", V + "/volumes/create", {"Name": "cmpv", "Labels": {"a": "b"}}); same("volume inspect", "GET", V + "/volumes/cmpv"); same("volumes", "GET", V + "/volumes"); same("volume remove", "DELETE", V + "/volumes/cmpv"); same("no such volume", "GET", V + "/volumes/cmpv")
for s in (D, K): call(s, "DELETE", V + "/volumes/cmpvol")
print(f"api: {ok} equal, {bad} different, {len(known)} fields of Docker left out on purpose"); 
if VERBOSE: print("\n".join(sorted(known)))
sys.exit(bad > 0)
