// Renders the README banner and the social preview from the HTML files next to this script.
// Usage: node docs/art/render.mjs [output.png ...]   (needs Chrome, Edge, Brave or Chromium; set BROWSER to pick one)
// The committed PNGs are the raw renders (no palette reduction).
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));

// [html file, query, CSS width, CSS height, output]. Everything is drawn at 2x.
const jobs = [
  ["banner.html", "", 800, 400, "banner.png"],
  ["social-preview.html", "", 640, 320, "social-preview.png"],
];

const candidates = [
  process.env.BROWSER,
  "C:/Program Files/Google/Chrome/Application/chrome.exe",
  "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
  "C:/Program Files/BraveSoftware/Brave-Browser/Application/brave.exe",
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "/usr/bin/chromium",
  "/usr/bin/google-chrome",
].filter(Boolean);
const browser = candidates.find((p) => existsSync(p));
if (!browser) throw new Error("no Chromium-based browser found; set BROWSER");

const only = process.argv.slice(2); // optional: output names to render
for (const [html, query, w, h, out] of jobs) {
  if (only.length && !only.includes(out)) continue;
  const profile = mkdtempSync(join(tmpdir(), "art-"));
  const url = pathToFileURL(join(here, html)).href + query;
  const r = spawnSync(browser, [
    "--headless=new", "--disable-gpu", "--hide-scrollbars", "--no-first-run",
    "--no-default-browser-check", "--allow-file-access-from-files", "--default-background-color=00000000",
    `--user-data-dir=${profile}`, `--window-size=${w},${h}`, "--force-device-scale-factor=2",
    "--virtual-time-budget=4000", `--screenshot=${join(here, out)}`, url,
  ], { stdio: "inherit" });
  rmSync(profile, { recursive: true, force: true });
  if (r.status !== 0) throw new Error(`${out}: browser exited with ${r.status}`);
  console.log(`${out} (${w * 2}x${h * 2})`);
}
