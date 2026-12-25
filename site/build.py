#!/usr/bin/env python3
"""Build the website: python3 site/build.py [output folder]. No dependencies.

Pages are HTML fragments in pages/<language>/, with a header of `key: value` lines.
Everything a search engine needs is written here once: titles, descriptions, canonical
and hreflang links, structured data, sitemap. Measured numbers come from docs/bench.json.
"""
import html, json, pathlib, re, shutil, sys, datetime

HERE = pathlib.Path(__file__).parent; ROOT = HERE.parent
OUT = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ROOT / "_site")
BASE = "https://astrosoftwaremoon.github.io/Kanguro/"
REPO = "https://github.com/AstroSoftwareMoon/Kanguro"
T = {
    "en": {"nav": [("switch", "Move from Docker"), ("pterodactyl", "Pterodactyl"), ("media", "Media server")], "home": "Home", "skip": "Skip to content", "other": "Español", "docs": "Documentation", "sec": "Security", "free": "Free software, Apache-2.0", "ind": "Independent project, not affiliated with Docker, Inc. or Pterodactyl."},
    "es": {"nav": [("switch", "Cambiar desde Docker"), ("pterodactyl", "Pterodactyl"), ("media", "Servidor multimedia")], "home": "Inicio", "skip": "Saltar al contenido", "other": "English", "docs": "Documentación", "sec": "Seguridad", "free": "Software libre, Apache-2.0", "ind": "Proyecto independiente, sin relación con Docker, Inc. ni con Pterodactyl."},
}

def read(f):
    head, body = f.read_text().split("\n---\n", 1)
    return dict(l.split(": ", 1) for l in head.splitlines() if ": " in l) | {"body": body}

pages = {}
for l in T:
    for f in sorted((HERE / "pages" / l).glob("*.html")):
        pages[l, f.stem] = read(f)

def url(l, k): return pages[l, k]["path"]
def rel(depth, target): return ("../" * depth + target) or "./"

def bench():
    f = ROOT / "docs/bench.json"
    return json.loads(f.read_text()) if f.exists() else None
B = bench()
def number(m):
    """{{bench run kanguro}}: a measured value, or a failure of the build. Never a guess."""
    t, e = m.group(1), m.group(2)
    v = B["results"][t][e]
    v = v.get("median_ms", v.get("mib", v.get("mib_per_container", v.get("seconds"))))
    return f"{v:.0f}" if v >= 10 else f"{v:.1f}"

def faq(body):
    qa = re.findall(r"<summary>(.*?)</summary>(.*?)</details>", body, re.S)
    strip = lambda s: html.unescape(re.sub(r"\s+", " ", re.sub(r"<[^>]+>", "", s))).strip()
    return {"@type": "FAQPage", "mainEntity": [{"@type": "Question", "name": strip(q), "acceptedAnswer": {"@type": "Answer", "text": strip(a)}} for q, a in qa]} if qa else None

shutil.rmtree(OUT, ignore_errors=True); OUT.mkdir(parents=True)
shutil.copytree(HERE / "static", OUT / "static")
for a in ("logo.svg", "icon.svg", "social.png", "switch.gif", "why.png", "why.es.png", "ui.png", "scan.png"):
    if (ROOT / "assets" / a).exists(): shutil.copy(ROOT / "assets" / a, OUT / "static" / a)
today = datetime.date.today().isoformat(); urls = []
for (l, k), p in pages.items():
    path = p["path"]; path = "" if path == "/" else path
    depth = path.count("/"); t = T[l]; o = "es" if l == "en" else "en"
    alt = {x: BASE + ("" if pages[x, k]["path"] == "/" else pages[x, k]["path"]) for x in T}
    body = re.sub(r"\{\{bench (\w+) (\w+)\}\}", number, p["body"])
    def static(m):
        if not (OUT / "static" / m.group(1)).exists(): sys.exit(f"{l}/{k}: static/{m.group(1)} does not exist")
        return rel(depth, "static/" + m.group(1))
    body = re.sub(r"\{\{static ([^}]+)\}\}", static, body)
    body = re.sub(r"\{\{page (\w+)\}\}", lambda m: rel(depth, "" if url(l, m.group(1)) == "/" else url(l, m.group(1))), body).replace("{{repo}}", REPO)
    if "{{" in body: sys.exit(f"{l}/{k}: unknown placeholder {body[body.index('{{'):][:60]}")
    graph = [{"@type": "SoftwareApplication", "name": "Kanguro", "description": p["description"], "applicationCategory": "DeveloperApplication", "operatingSystem": "Linux, Windows", "license": "https://www.apache.org/licenses/LICENSE-2.0", "url": BASE, "image": BASE + "static/social.png", "codeRepository": REPO, "offers": {"@type": "Offer", "price": "0", "priceCurrency": "EUR"}}] if k == "index" else [
        {"@type": "TechArticle", "headline": p["title"], "description": p["description"], "inLanguage": l, "image": BASE + "static/social.png", "dateModified": today, "author": {"@type": "Organization", "name": "Kanguro"}},
        {"@type": "BreadcrumbList", "itemListElement": [{"@type": "ListItem", "position": 1, "name": "Kanguro", "item": alt[l].rsplit("/", 2)[0] + "/"}, {"@type": "ListItem", "position": 2, "name": p["title"], "item": alt[l]}]}]
    if faq(body): graph.append(faq(body))
    ld = json.dumps({"@context": "https://schema.org", "@graph": graph}, ensure_ascii=False).replace("</", "<\\/")
    nav = "".join(f'<a href="{rel(depth, url(l, n))}"{" aria-current=page" if n == k else ""}>{x}</a>' for n, x in t["nav"])
    e = lambda s: html.escape(s, quote=True)
    out = f'''<!doctype html>
<html lang="{l}">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{e(p["title"])}</title>
<meta name="description" content="{e(p["description"])}">
<link rel="canonical" href="{alt[l]}">
<link rel="alternate" hreflang="en" href="{alt["en"]}">
<link rel="alternate" hreflang="es" href="{alt["es"]}">
<link rel="alternate" hreflang="x-default" href="{alt["en"]}">
<meta property="og:type" content="{"website" if k == "index" else "article"}">
<meta property="og:site_name" content="Kanguro">
<meta property="og:title" content="{e(p["title"])}">
<meta property="og:description" content="{e(p["description"])}">
<meta property="og:url" content="{alt[l]}">
<meta property="og:image" content="{BASE}static/social.png">
<meta property="og:image:width" content="1200"><meta property="og:image:height" content="630">
<meta property="og:locale" content="{"en_US" if l == "en" else "es_ES"}">
<meta name="twitter:card" content="summary_large_image">
<meta name="theme-color" content="#B9502E">
<link rel="icon" type="image/svg+xml" href="{rel(depth, "static/icon.svg")}">
<link rel="preload" href="{rel(depth, "static/baloo2-700.woff2")}" as="font" type="font/woff2" crossorigin>
<link rel="stylesheet" href="{rel(depth, "static/style.css")}">
<script type="application/ld+json">{ld}</script>
</head>
<body>
<a class="skip" href="#main">{t["skip"]}</a>
<div class="wrap">
<header class="top"><a class="brand" href="{rel(depth, "" if url(l, "index") == "/" else url(l, "index"))}"><img src="{rel(depth, "static/icon.svg")}" alt="" width="40" height="40">kanguro</a>
<nav class="main" aria-label="{t["home"]}">{nav}<a href="{REPO}">GitHub</a><a href="{rel(depth, "" if url(o, k) == "/" else url(o, k))}" lang="{o}" hreflang="{o}">{t["other"]}</a></nav></header>
<main id="main">
{body.strip()}
</main>
</div>
<footer><div class="wrap"><span>{t["free"]}</span><a href="{REPO}/tree/main/docs">{t["docs"]}</a><a href="{REPO}/blob/main/SECURITY.md">{t["sec"]}</a><span>{t["ind"]}</span></div></footer>
</body>
</html>
'''
    f = OUT / path / "index.html" if path else OUT / "index.html"; f.parent.mkdir(parents=True, exist_ok=True); f.write_text(out)
    urls.append(f'<url><loc>{alt[l]}</loc><lastmod>{today}</lastmod>' + "".join(f'<xhtml:link rel="alternate" hreflang="{x}" href="{u}"/>' for x, u in alt.items()) + "</url>")
    if not 20 <= len(p["title"]) <= 65: print(f"warning: {l}/{k}: title of {len(p['title'])} characters")
    if not 80 <= len(p["description"]) <= 165: print(f"warning: {l}/{k}: description of {len(p['description'])} characters")
(OUT / "sitemap.xml").write_text('<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9" xmlns:xhtml="http://www.w3.org/1999/xhtml">\n' + "\n".join(urls) + "\n</urlset>\n")
(OUT / "robots.txt").write_text(f"User-agent: *\nAllow: /\nSitemap: {BASE}sitemap.xml\n")
(OUT / ".nojekyll").write_text("")
shutil.copy(OUT / "index.html", OUT / "404.html"); s = (OUT / "404.html").read_text(); s = re.sub(r'(href|src)="(?!https?:|#)(\./)?([^"]*)"', lambda m: f'{m.group(1)}="{BASE}{m.group(3)}"', s).replace("<head>", '<head>\n<meta name="robots" content="noindex">'); (OUT / "404.html").write_text(s)
print(f"{len(pages)} pages in {OUT}")
