#!/usr/bin/env node
import { spawnSync, execFileSync } from "node:child_process";
import crypto from "node:crypto";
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
      return { target: "x86_64-unknown-linux-musl", ext: "tar.gz", bin: "brakecheck" };
    case "linux-arm64":
      return { target: "aarch64-unknown-linux-musl", ext: "tar.gz", bin: "brakecheck" };
    case "darwin-arm64":
      return { target: "aarch64-apple-darwin", ext: "tar.gz", bin: "brakecheck" };
    case "darwin-x64":
      return { target: "x86_64-apple-darwin", ext: "tar.gz", bin: "brakecheck" };
    case "win32-x64":
      return { target: "x86_64-pc-windows-msvc", ext: "zip", bin: "brakecheck.exe" };
    default:
      throw new Error(
        `Unsupported platform ${key}. Build from source with: cargo install --locked --git https://github.com/${REPO}`
      );
  }
}

function parseExpectedSha256(sumsText, archiveName) {
  for (const line of sumsText.split(/\r?\n/)) {
    const match = line.trim().match(/^([0-9a-fA-F]{64})\s+(.+)$/);
    if (match && match[2].trim() === archiveName) {
      return match[1].toLowerCase();
    }
  }
  return null;
}

async function ensureBinary() {
  const info = resolveTarget();
  const cacheDir = path.join(os.homedir(), ".cache", "brakecheck", VERSION, info.target);
  const binPath = path.join(cacheDir, info.bin);
  if (fs.existsSync(binPath)) {
    return binPath;
  }

  fs.mkdirSync(cacheDir, { recursive: true });
  const tmpDir = fs.mkdtempSync(path.join(cacheDir, ".tmp-"));
  const archiveName = `brakecheck-${info.target}.${info.ext}`;
  const baseUrl = `https://github.com/${REPO}/releases/download/${VERSION}`;

  try {
    const [archiveRes, sumsRes] = await Promise.all([
      fetch(`${baseUrl}/${archiveName}`, { redirect: "follow" }),
      fetch(`${baseUrl}/SHA256SUMS.txt`, { redirect: "follow" }),
    ]);
    if (!archiveRes.ok) {
      throw new Error(`Failed to download ${baseUrl}/${archiveName} (HTTP ${archiveRes.status})`);
    }
    if (!sumsRes.ok) {
      throw new Error(`Failed to download ${baseUrl}/SHA256SUMS.txt (HTTP ${sumsRes.status})`);
    }

    const buf = Buffer.from(await archiveRes.arrayBuffer());
    const expected = parseExpectedSha256(await sumsRes.text(), archiveName);
    if (!expected) {
      throw new Error(`Checksum entry for ${archiveName} not found in SHA256SUMS.txt`);
    }
    const actual = crypto.createHash("sha256").update(buf).digest("hex").toLowerCase();
    if (actual !== expected) {
      throw new Error(`Checksum mismatch for ${archiveName}: expected ${expected}, got ${actual}`);
    }

    const archivePath = path.join(tmpDir, archiveName);
    fs.writeFileSync(archivePath, buf);

    if (info.ext === "tar.gz") {
      execFileSync("tar", ["-xzf", archivePath, "-C", tmpDir], { stdio: "ignore" });
    } else {
      execFileSync(
        "powershell",
        [
          "-NoProfile",
          "-Command",
          `Expand-Archive -Path '${archivePath.replace(/'/g, "''")}' -DestinationPath '${tmpDir.replace(/'/g, "''")}' -Force`,
        ],
        { stdio: "ignore" }
      );
    }

    const extractedBin = path.join(tmpDir, info.bin);
    if (!fs.existsSync(extractedBin)) {
      throw new Error(`Archive extracted but ${info.bin} was not found`);
    }
    if (info.ext === "tar.gz") {
      fs.chmodSync(extractedBin, 0o755);
    }

    try {
      fs.renameSync(extractedBin, binPath);
    } catch (renameErr) {
      // Another concurrent invocation may have won the race on Windows
      if (!fs.existsSync(binPath)) {
        throw renameErr;
      }
    }
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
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
