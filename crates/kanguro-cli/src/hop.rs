//! `kanguro hop`: from a folder with code to a running container.

use crate::{open, runargs, term};
use kanguro_image::Reference;
use kanguro_runtime::{CreateBody, Error, HostConfig, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(clap::Args)]
pub struct HopArgs {
    /// Project folder
    #[arg(default_value = ".")]
    path: PathBuf,
    /// Do not ask
    #[arg(short, long)]
    yes: bool,
    /// Port of the application
    #[arg(short, long)]
    port: Option<u16>,
    /// Save the Dockerfile in the project
    #[arg(short, long)]
    write: bool,
    /// Only show the Dockerfile
    #[arg(long)]
    print: bool,
}

pub struct Guess {
    pub kind: &'static str,
    pub dockerfile: String,
    pub port: u16,
}

pub fn detect(dir: &Path) -> Option<Guess> {
    let has = |f: &str| dir.join(f).exists();
    let text = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
    let g = |kind, port, d: String| Some(Guess { kind, dockerfile: d, port });
    if has("package.json") {
        let p: serde_json::Value = serde_json::from_str(&text("package.json")).unwrap_or_default();
        let (install, run) = if has("pnpm-lock.yaml") {
            ("corepack enable && pnpm install --frozen-lockfile", "pnpm")
        } else if has("yarn.lock") {
            ("corepack enable && yarn install --frozen-lockfile", "yarn")
        } else if has("package-lock.json") {
            ("npm ci", "npm")
        } else {
            ("npm install", "npm")
        };
        let build = if p["scripts"]["build"].is_string() { format!("RUN {run} run build\n") } else { String::new() };
        let start = if p["scripts"]["start"].is_string() {
            format!("CMD [\"{run}\", \"run\", \"start\"]")
        } else {
            format!("CMD [\"node\", \"{}\"]", p["main"].as_str().unwrap_or("index.js"))
        };
        // Packages that need system libraries on slim images.
        let deps = p["dependencies"].as_object();
        let mut apt = Vec::new();
        if deps.is_some_and(|d| d.contains_key("canvas")) {
            apt.extend(["build-essential", "libcairo2-dev", "libpango1.0-dev", "libjpeg-dev", "libgif-dev", "librsvg2-dev", "python3"]);
        }
        if deps.is_some_and(|d| d.keys().any(|k| k.contains("ffmpeg") || k == "@discordjs/voice")) {
            apt.push("ffmpeg");
        }
        let apt = if apt.is_empty() {
            String::new()
        } else {
            format!("RUN apt-get update && apt-get install -y --no-install-recommends {} && rm -rf /var/lib/apt/lists/*\n", apt.join(" "))
        };
        return g(
            "Node.js",
            3000,
            format!(
                "FROM node:22-slim\nWORKDIR /app\nENV NODE_ENV=production PORT=3000\n{apt}COPY package*.json {}./\nRUN --mount=type=cache,target=/root/.npm {install}\nCOPY . .\n{build}USER node\nEXPOSE 3000\n{start}\n",
                if has("pnpm-lock.yaml") {
                    "pnpm-lock.yaml "
                } else if has("yarn.lock") {
                    "yarn.lock "
                } else {
                    ""
                }
            ),
        );
    }
    if has("requirements.txt") || has("pyproject.toml") {
        let install = if has("requirements.txt") {
            "COPY requirements.txt .\nRUN pip install --no-cache-dir -r requirements.txt\nCOPY . .\n"
        } else {
            "COPY . .\nRUN pip install --no-cache-dir .\n"
        };
        let deps = (text("requirements.txt") + &text("pyproject.toml")).to_lowercase();
        let main = ["main.py", "app.py", "bot.py", "server.py", "run.py"].iter().find(|f| has(f)).unwrap_or(&"main.py");
        let module = main.trim_end_matches(".py");
        let cmd = if has("manage.py") {
            "CMD [\"python\", \"manage.py\", \"runserver\", \"0.0.0.0:8000\"]".to_string()
        } else if deps.contains("fastapi") || deps.contains("uvicorn") {
            format!("CMD [\"uvicorn\", \"{module}:app\", \"--host\", \"0.0.0.0\", \"--port\", \"8000\"]")
        } else if deps.contains("flask") {
            format!("CMD [\"flask\", \"--app\", \"{module}\", \"run\", \"--host\", \"0.0.0.0\", \"--port\", \"8000\"]")
        } else {
            format!("CMD [\"python\", \"{main}\"]")
        };
        return g(
            "Python",
            8000,
            format!(
                "FROM python:3.13-slim\nWORKDIR /app\nENV PYTHONUNBUFFERED=1\n{install}RUN useradd -m app\nUSER app\nEXPOSE 8000\n{cmd}\n"
            ),
        );
    }
    if has("go.mod") {
        return g("Go", 8080, "FROM golang:1.24-alpine AS build\nWORKDIR /src\nCOPY go.* ./\nRUN go mod download\nCOPY . .\nRUN CGO_ENABLED=0 go build -o /app .\n\nFROM alpine\nRUN adduser -D app\nUSER app\nCOPY --from=build /app /app\nEXPOSE 8080\nCMD [\"/app\"]\n".into());
    }
    if has("Cargo.toml") {
        let name = text("Cargo.toml")
            .lines()
            .skip_while(|l| l.trim() != "[package]")
            .find_map(|l| l.trim().strip_prefix("name")?.trim().strip_prefix('=').map(|v| v.trim().trim_matches('"').to_string()))
            .unwrap_or_else(|| "app".into());
        return g(
            "Rust",
            8080,
            format!(
                "FROM rust:1-slim AS build\nWORKDIR /src\nCOPY . .\nRUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/src/target cargo build --release && cp target/release/{name} /app\n\nFROM debian:stable-slim\nRUN useradd -m app\nUSER app\nCOPY --from=build /app /app\nEXPOSE 8080\nCMD [\"/app\"]\n"
            ),
        );
    }
    if has("pom.xml") || has("build.gradle") || has("build.gradle.kts") {
        let (img, cmd, jar) = if has("pom.xml") {
            ("maven:3-eclipse-temurin-21", "mvn -q package -DskipTests", "target")
        } else {
            ("gradle:8-jdk21", "gradle -q build -x test", "build/libs")
        };
        return g(
            "Java",
            8080,
            format!(
                "FROM {img} AS build\nWORKDIR /src\nCOPY . .\nRUN {cmd} && cp $(ls {jar}/*.jar | grep -v plain | head -1) /app.jar\n\nFROM eclipse-temurin:21-jre\nRUN useradd -m app\nUSER app\nCOPY --from=build /app.jar /app.jar\nEXPOSE 8080\nCMD [\"java\", \"-jar\", \"/app.jar\"]\n"
            ),
        );
    }
    if has("composer.json") || has("index.php") {
        let root = if has("public/index.php") {
            "RUN sed -ri 's!/var/www/html!/var/www/html/public!g' /etc/apache2/sites-available/*.conf && a2enmod rewrite\n"
        } else {
            ""
        };
        let comp = if has("composer.json") {
            "COPY --from=composer:2 /usr/bin/composer /usr/bin/composer\nRUN composer install --no-dev --no-interaction --optimize-autoloader\n"
        } else {
            ""
        };
        return g("PHP", 80, format!("FROM php:8.4-apache\nWORKDIR /var/www/html\nCOPY . .\n{comp}{root}EXPOSE 80\n"));
    }
    if has("Gemfile") {
        return g("Ruby", 3000, "FROM ruby:3-slim\nWORKDIR /app\nRUN apt-get update && apt-get install -y --no-install-recommends build-essential && rm -rf /var/lib/apt/lists/*\nCOPY Gemfile* ./\nRUN bundle install\nCOPY . .\nEXPOSE 3000\nCMD [\"bundle\", \"exec\", \"rackup\", \"--host\", \"0.0.0.0\", \"--port\", \"3000\"]\n".into());
    }
    if has("index.html") {
        return g("static website", 80, "FROM nginx:alpine\nCOPY . /usr/share/nginx/html\nEXPOSE 80\n".into());
    }
    None
}

fn exposed(e: &kanguro_runtime::Engine, tag: &Reference) -> Option<u16> {
    let im = e.store.resolve(&tag.familiar()).ok()?;
    let c = e.store.config(&im.id).ok()?;
    c.config.exposed_ports.keys().find_map(|p| p.split('/').next()?.parse().ok())
}

pub fn run(a: HopArgs) -> Result<i32> {
    let dir = a.path.canonicalize().map_err(|e| Error::NotFound(format!("{}: {e}", a.path.display())))?;
    if ["compose.yaml", "compose.yml", "docker-compose.yml", "docker-compose.yaml"].iter().any(|f| dir.join(f).exists()) {
        term::note(tr!("This project already has a Compose file. Start it with `kanguro compose up -d`."));
        return Ok(0);
    }
    let name = kanguro_compose::model::normalize_name(&dir.file_name().unwrap_or_default().to_string_lossy());
    let name = if name.len() < 2 { "app".to_string() } else { name };
    let own = dir.join("Dockerfile").exists();
    let g = match detect(&dir) {
        Some(g) => g,
        None if own => Guess { kind: "Dockerfile", dockerfile: String::new(), port: 8080 },
        None => {
            return Err(Error::NotFound(format!(
                "could not tell what kind of project {} is. Supported: Node.js, Python, Go, Rust, Java, PHP, Ruby and static websites. Write a Dockerfile and use `kanguro build`",
                dir.display()
            )));
        }
    };
    let port = a.port.unwrap_or(g.port);
    println!("{} {}", term::brand("🦘"), tr!("Looks like a {} project", g.kind));
    if own {
        term::note(tr!("Using the Dockerfile that is already there."));
    } else {
        println!("\n{}\n", g.dockerfile.trim_end().lines().map(|l| format!("  {} {l}", term::dim("│"))).collect::<Vec<_>>().join("\n"));
    }
    if a.print {
        return Ok(0);
    }
    if !a.yes && !term::confirm(&tr!("Build it and run it on http://127.0.0.1:{}?", port)) {
        return Ok(1);
    }
    if a.write && !own {
        std::fs::write(dir.join("Dockerfile"), &g.dockerfile)?;
        if !dir.join(".dockerignore").exists() {
            std::fs::write(dir.join(".dockerignore"), ".git\nnode_modules\ntarget\n__pycache__\n.env\n*.log\n")?;
        }
        term::ok(tr!("Saved Dockerfile and .dockerignore"));
    }
    let e = open()?;
    let tag = Reference::parse(&format!("{name}:hop"))?;
    // Secrets and build output stay out of the image even without a .dockerignore.
    let o = kanguro_build::Options {
        context: dir,
        inline: (!own).then(|| g.dockerfile.clone()),
        tags: vec![tag.clone()],
        cancel: crate::build::cancel_on_signal(),
        ..Default::default()
    };
    kanguro_build::build(&e, o, Arc::new(crate::build::TermLog::new()))?;
    // With a Dockerfile of the project, the port is the one it declares.
    let inner = if own { exposed(&e, &tag).unwrap_or(port) } else { g.port };
    if let Ok(old) = e.find(&name) {
        if old.config.labels.contains_key("dev.kanguro.hop") {
            e.remove(&old.id, true, false)?;
        } else {
            return Err(Error::Conflict(format!("there is already a container named {name} that was not created by hop")));
        }
    }
    let (port_bindings, _) = runargs::port_map(&[format!("{port}:{inner}")], runargs::default_ip())?;
    let mut body = CreateBody {
        host_config: HostConfig {
            port_bindings,
            restart_policy: kanguro_runtime::RestartPolicy::parse("unless-stopped")?,
            init: Some(true),
            ..Default::default()
        },
        ..Default::default()
    };
    body.config.image = tag.familiar();
    body.config.env = vec![format!("PORT={inner}")];
    body.config.labels.insert("dev.kanguro.hop".into(), "1".into());
    let id = e.create(Some(&name), body)?.id;
    e.start(&id)?;
    for _ in 0..30 {
        std::thread::sleep(std::time::Duration::from_millis(200));
        let s = e.state(&id);
        if !s.status.is_up() || s.restart_count > 0 {
            term::warn(tr!("It started and stopped again. This is what `kanguro why {}` says:", name));
            return crate::why::run(&name).map(|_| 1);
        }
        if kanguro_migrate::switch::listening(s.pid).iter().any(|p| p.1 == inner) {
            term::ok(tr!("{} is running on {}", name, term::bold(&format!("http://127.0.0.1:{port}"))));
            return Ok(0);
        }
    }
    term::ok(tr!("{} is running, but nothing listens on port {} yet. See `kanguro logs {}`", name, inner, name));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recognises_projects() {
        let t = tempfile::tempdir().unwrap();
        let mk = |f: &str, c: &str| {
            let d = t.path().join(f.replace(['.', '/'], "_"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(f), c).unwrap();
            detect(&d).unwrap()
        };
        let n = mk("package.json", r#"{"scripts":{"start":"x","build":"y"},"dependencies":{"canvas":"1"}}"#);
        assert!(n.kind == "Node.js" && n.dockerfile.contains("libcairo2-dev") && n.dockerfile.contains("npm run build"));
        assert!(mk("requirements.txt", "FastAPI").dockerfile.contains("uvicorn"));
        assert_eq!(mk("go.mod", "").kind, "Go");
        assert!(mk("Cargo.toml", "[package]\nname = \"zap\"").dockerfile.contains("release/zap"));
        assert_eq!(mk("index.html", "").port, 80);
        assert!(detect(t.path()).is_none());
        // Every template must be a valid Dockerfile.
        for f in ["package.json", "requirements.txt", "go.mod", "Cargo.toml", "pom.xml", "index.php", "Gemfile", "index.html"] {
            kanguro_build::dockerfile::parse(&mk(f, "{}").dockerfile).unwrap();
        }
    }
}
