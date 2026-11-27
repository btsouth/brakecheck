#!/usr/bin/env node
import { spawnSync, execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkg = JSON.parse(fs.readFileSync(path.join(__dirname, "../package.json"), "utf8"));
const VERSION = `v${pkg.version}`;
const REPO = process.env.BRAKECHECK_REPO || "btsouth/brakecheck";

function resolveTarget() {
  const key = `${process.platform}-${process.arch}`;
  switch (key) {
    case "linux-x64":
      return { target: "x86_64-unknown-linux-gnu", ext: "tar.gz", bin: "brakecheck" };
    case "linux-arm64":
      return { target: "aarch64-unknown-linux-gnu", ext: "tar.gz", bin: "brakecheck" };
    case "darwin-arm64":
      return { target: "aarch64-apple-darwin", ext: "tar.gz", bin: "brakecheck" };
    case "darwin-x64":
      return { target: "x86_64-apple-darwin", ext: "tar.gz", bin: "brakecheck" };
    case "win32-x64":
      return { target: "x86_64-pc-windows-msvc", ext: "zip", bin: "brakecheck.exe" };
    default:
      throw new Error(`Unsupported platform ${key}. Build from source with: cargo install --locked brakecheck`);
  }
}

async function ensureBinary() {
  const info = resolveTarget();
  const cacheDir = path.join(os.homedir(), ".cache", "brakecheck", VERSION, info.target);
  const binPath = path.join(cacheDir, info.bin);
  if (fs.existsSync(binPath)) {
    return binPath;
  }

  fs.mkdirSync(cacheDir, { recursive: true });
  const archiveName = `brakecheck-${info.target}.${info.ext}`;
  const url = `https://github.com/${REPO}/releases/download/${VERSION}/${archiveName}`;
  const archivePath = path.join(cacheDir, archiveName);

  const res = await fetch(url, { redirect: "follow" });
  if (!res.ok) {
    throw new Error(`Failed to download ${url} (HTTP ${res.status})`);
  }
  const buf = Buffer.from(await res.arrayBuffer());
  fs.writeFileSync(archivePath, buf);

  try {
    if (info.ext === "tar.gz") {
      execFileSync("tar", ["-xzf", archivePath, "-C", cacheDir], { stdio: "ignore" });
      fs.chmodSync(binPath, 0o755);
    } else {
      execFileSync(
        "powershell",
        [
          "-NoProfile",
          "-Command",
          `Expand-Archive -Path '${archivePath.replace(/'/g, "''")}' -DestinationPath '${cacheDir.replace(/'/g, "''")}' -Force`,
        ],
        { stdio: "ignore" }
      );
    }
  } finally {
    fs.rmSync(archivePath, { force: true });
  }

  if (!fs.existsSync(binPath)) {
    throw new Error(`Archive extracted but ${binPath} was not found`);
  }
  return binPath;
}

try {
  const bin = await ensureBinary();
  const result = spawnSync(bin, process.argv.slice(2), { stdio: "inherit" });
  if (result.error) throw result.error;
  process.exit(result.status ?? 1);
} catch (err) {
  console.error(`brakecheck: ${err.message}`);
  process.exit(2);
}
