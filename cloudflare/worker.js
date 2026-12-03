/**
 * CamSpeak Cloudflare Worker — Release Manifest, Streaming Installer Proxy & Download Page
 *
 * Architecture:
 * - Serves GET /latest.json for PC and Android in-app Cloudflare update checks.
 * - Streams GET /download/windows and GET /download/android directly from GitHub Releases
 *   without buffering bodies in Worker memory.
 * - Serves GET / as a clean, fast download page with live version, sizes, and SHA-256 hashes.
 * - Caches GitHub release metadata at Cloudflare's edge (5 min TTL; ?fresh=1 bypasses cache).
 */

const GITHUB_REPO = "Yeamin-Sheikh/CamSpeak";
const GITHUB_API_LATEST = `https://api.github.com/repos/${GITHUB_REPO}/releases/latest`;
const GITHUB_REPO_URL = `https://github.com/${GITHUB_REPO}`;
const MANIFEST_TTL_SECONDS = 300;

function securityHeaders(extra = {}) {
  return {
    "X-Content-Type-Options": "nosniff",
    "Referrer-Policy": "no-referrer",
    "X-Frame-Options": "DENY",
    ...extra,
  };
}

function formatBytes(bytes) {
  if (!bytes || bytes <= 0) return "—";
  const mb = bytes / (1024 * 1024);
  if (mb >= 1) return `${mb.toFixed(1)} MB`;
  return `${Math.round(bytes / 1024)} KB`;
}

function escapeHtml(str) {
  return String(str ?? "")
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

/**
 * Fetches latest GitHub Release metadata and merges SHA-256 digests from checksums.json
 * (or GitHub's native asset.digest field as fallback).
 */
async function fetchUpstreamManifest(origin, fresh = false) {
  const cache = caches.default;
  const cacheKey = new Request(`${origin}/__internal/manifest-v1`, { method: "GET" });

  if (!fresh) {
    const cached = await cache.match(cacheKey);
    if (cached) {
      return await cached.json();
    }
  }

  const ghHeaders = {
    "User-Agent": "CamSpeak-Cloudflare-Worker/1.0",
    "Accept": "application/vnd.github+json",
  };

  const relResp = await fetch(GITHUB_API_LATEST, { headers: ghHeaders });
  if (!relResp.ok) {
    throw new Error(`GitHub Releases API returned HTTP ${relResp.status}`);
  }
  const rel = await relResp.json();
  const assets = Array.isArray(rel.assets) ? rel.assets : [];

  const winAsset = assets.find((a) => /^CamSpeak-Setup-.*\.exe$/i.test(a.name));
  const apkAsset = assets.find((a) => /^CamSpeak-Android-.*\.apk$/i.test(a.name));
  const checksumAsset = assets.find((a) => a.name.toLowerCase() === "checksums.json");

  let checksums = {};
  if (checksumAsset?.browser_download_url) {
    try {
      const csResp = await fetch(checksumAsset.browser_download_url, {
        headers: { "User-Agent": "CamSpeak-Cloudflare-Worker/1.0" },
        redirect: "follow",
      });
      if (csResp.ok) {
        checksums = await csResp.json();
      }
    } catch {
      // Fallback to GitHub asset.digest if checksums.json fetch fails transiently.
    }
  }

  const extractDigest = (asset, checksumEntry) => {
    if (checksumEntry?.sha256 && /^[a-f0-9]{64}$/i.test(checksumEntry.sha256)) {
      return checksumEntry.sha256.toLowerCase();
    }
    const raw = asset?.digest || "";
    const stripped = raw.startsWith("sha256:") ? raw.slice(7) : raw;
    return /^[a-f0-9]{64}$/i.test(stripped) ? stripped.toLowerCase() : "";
  };

  const version = String(rel.tag_name || "1.0.0").replace(/^v/i, "");
  const manifest = {
    version,
    released_at: rel.published_at || "",
    notes: (rel.body || "").trim(),
    windows: winAsset
      ? {
          url: `${origin}/download/windows`,
          upstream_url: winAsset.browser_download_url,
          sha256: extractDigest(winAsset, checksums.windows),
          size_bytes: winAsset.size || checksums.windows?.size_bytes || 0,
          filename: winAsset.name,
        }
      : null,
    android: apkAsset
      ? {
          url: `${origin}/download/android`,
          upstream_url: apkAsset.browser_download_url,
          sha256: extractDigest(apkAsset, checksums.android),
          size_bytes: apkAsset.size || checksums.android?.size_bytes || 0,
          filename: apkAsset.name,
        }
      : null,
  };

  const cacheResp = new Response(JSON.stringify(manifest), {
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      "Cache-Control": `public, max-age=${MANIFEST_TTL_SECONDS}`,
    },
  });
  await cache.put(cacheKey, cacheResp);
  return manifest;
}

/**
 * Strips internal upstream URL before returning the public /latest.json manifest.
 */
function publicManifest(m) {
  return {
    version: m.version,
    released_at: m.released_at,
    notes: m.notes,
    windows: m.windows
      ? {
          url: m.windows.url,
          sha256: m.windows.sha256,
          size_bytes: m.windows.size_bytes,
          filename: m.windows.filename,
        }
      : null,
    android: m.android
      ? {
          url: m.android.url,
          sha256: m.android.sha256,
          size_bytes: m.android.size_bytes,
          filename: m.android.filename,
        }
      : null,
  };
}

/**
 * Streams a release binary straight from GitHub's CDN through Cloudflare without buffering.
 */
async function streamArtifact(artifact, isHead) {
  if (!artifact?.upstream_url) {
    return new Response("Release artifact not published yet.", {
      status: 404,
      headers: securityHeaders({ "Content-Type": "text/plain; charset=utf-8" }),
    });
  }

  const upstream = await fetch(artifact.upstream_url, {
    method: isHead ? "HEAD" : "GET",
    headers: { "User-Agent": "CamSpeak-Cloudflare-Worker/1.0" },
    redirect: "follow",
  });

  if (!upstream.ok) {
    return new Response(`Upstream download returned HTTP ${upstream.status}`, {
      status: 502,
      headers: securityHeaders({ "Content-Type": "text/plain; charset=utf-8" }),
    });
  }

  const isApk = artifact.filename.toLowerCase().endsWith(".apk");
  const contentType = isApk
    ? "application/vnd.android.package-archive"
    : "application/vnd.microsoft.portable-executable";

  const headers = securityHeaders({
    "Content-Type": contentType,
    "Content-Disposition": `attachment; filename="${artifact.filename}"`,
    "Cache-Control": "public, max-age=300",
  });
  const len = upstream.headers.get("content-length") || (artifact.size_bytes ? String(artifact.size_bytes) : null);
  if (len) headers["Content-Length"] = len;
  if (artifact.sha256) headers["X-CamSpeak-SHA256"] = artifact.sha256;

  return new Response(isHead ? null : upstream.body, {
    status: 200,
    headers,
  });
}

function renderLandingPage(manifest) {
  const ver = escapeHtml(manifest?.version || "1.0.4");
  const releasedRaw = manifest?.released_at || "";
  const releasedDate = releasedRaw
    ? escapeHtml(
        new Date(releasedRaw).toLocaleDateString("en-US", {
          year: "numeric",
          month: "short",
          day: "numeric",
        }),
      )
    : "Latest release";
  const releaseNotes = escapeHtml(
    manifest?.notes ||
      "Encrypted Windows 11 virtual camera, 48 kHz virtual microphone, USB and Wi-Fi auto-reconnect.",
  );
  const winName = escapeHtml(manifest?.windows?.filename || `CamSpeak-Setup-${ver}.exe`);
  const winSize = formatBytes(manifest?.windows?.size_bytes);
  const winSha = escapeHtml(manifest?.windows?.sha256 || "Pending release");
  const apkName = escapeHtml(manifest?.android?.filename || `CamSpeak-Android-${ver}.apk`);
  const apkSize = formatBytes(manifest?.android?.size_bytes);
  const apkSha = escapeHtml(manifest?.android?.sha256 || "Pending release");

  return `<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <meta name="color-scheme" content="light dark" />
  <title>CamSpeak — Native Android Webcam and Microphone for Windows 11</title>
  <meta name="description" content="Turn any Android phone into a low-latency, end-to-end encrypted Windows 11 virtual camera and microphone over USB or Wi-Fi." />
  <link rel="preconnect" href="https://fonts.googleapis.com" />
  <link rel="preconnect" href="https://fonts.gstatic.com" crossorigin />
  <link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=JetBrains+Mono:wght@400;500;600&family=Plus+Jakarta+Sans:wght@400;500;600;700&display=swap" />
  <link rel="icon" type="image/svg+xml" href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 32 32' fill='none'%3E%3Crect x='1.5' y='1.5' width='29' height='29' rx='7.5' fill='%2313181D' stroke='%2326313B'/%3E%3Ccircle cx='13.8' cy='16' r='6.3' stroke='%23F3F6F8' stroke-width='2.1'/%3E%3Ccircle cx='13.8' cy='16' r='2.2' fill='%2310B981'/%3E%3Cpath d='M22.3 12.1A5.7 5.7 0 0 1 22.3 19.9' stroke='%2310B981' stroke-width='1.9' stroke-linecap='round'/%3E%3C/svg%3E" />
  <style>
    :root {
      --bg-light: #f6f8fa;
      --surface-light: #ffffff;
      --surface-subtle-light: #eef2f5;
      --border-light: #dce3ea;
      --border-strong-light: #c2ccd6;
      --ink-light: #10161c;
      --ink-muted-light: #52606e;
      --accent-light: #059669;
      --accent-hover-light: #047857;
      --accent-ink-light: #ffffff;
      --scroll-track-light: #eef2f5;
      --scroll-thumb-light: #aebac6;

      --bg-dark: #0d1116;
      --surface-dark: #141a21;
      --surface-subtle-dark: #1b232c;
      --border-dark: #25313d;
      --border-strong-dark: #354556;
      --ink-dark: #f0f4f8;
      --ink-muted-dark: #8e9ead;
      --accent-dark: #10b981;
      --accent-hover-dark: #059669;
      --accent-ink-dark: #061b13;
      --scroll-track-dark: #141a21;
      --scroll-thumb-dark: #3b4b5c;

      --bg: var(--bg-light);
      --surface: var(--surface-light);
      --surface-subtle: var(--surface-subtle-light);
      --border: var(--border-light);
      --border-strong: var(--border-strong-light);
      --ink: var(--ink-light);
      --ink-muted: var(--ink-muted-light);
      --accent: var(--accent-light);
      --accent-hover: var(--accent-hover-light);
      --accent-ink: var(--accent-ink-light);
      --scroll-track: var(--scroll-track-light);
      --scroll-thumb: var(--scroll-thumb-light);

      color-scheme: light dark;
      accent-color: var(--accent);
      scrollbar-color: var(--scroll-thumb) var(--scroll-track);
      scrollbar-width: thin;

      --font-sans: "Plus Jakarta Sans", -apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif;
      --font-mono: "JetBrains Mono", ui-monospace, "Cascadia Mono", Consolas, monospace;
    }

    @media (prefers-color-scheme: dark) {
      :root {
        --bg: var(--bg-dark);
        --surface: var(--surface-dark);
        --surface-subtle: var(--surface-subtle-dark);
        --border: var(--border-dark);
        --border-strong: var(--border-strong-dark);
        --ink: var(--ink-dark);
        --ink-muted: var(--ink-muted-dark);
        --accent: var(--accent-dark);
        --accent-hover: var(--accent-hover-dark);
        --accent-ink: var(--accent-ink-dark);
        --scroll-track: var(--scroll-track-dark);
        --scroll-thumb: var(--scroll-thumb-dark);
      }
    }

    @supports (color: light-dark(white, black)) {
      :root {
        --bg: light-dark(var(--bg-light), var(--bg-dark));
        --surface: light-dark(var(--surface-light), var(--surface-dark));
        --surface-subtle: light-dark(var(--surface-subtle-light), var(--surface-subtle-dark));
        --border: light-dark(var(--border-light), var(--border-dark));
        --border-strong: light-dark(var(--border-strong-light), var(--border-strong-dark));
        --ink: light-dark(var(--ink-light), var(--ink-dark));
        --ink-muted: light-dark(var(--ink-muted-light), var(--ink-muted-dark));
        --accent: light-dark(var(--accent-light), var(--accent-dark));
        --accent-hover: light-dark(var(--accent-hover-light), var(--accent-hover-dark));
        --accent-ink: light-dark(var(--accent-ink-light), var(--accent-ink-dark));
        --scroll-track: light-dark(var(--scroll-track-light), var(--scroll-track-dark));
        --scroll-thumb: light-dark(var(--scroll-thumb-light), var(--scroll-thumb-dark));
      }
    }

    @supports not (scrollbar-color: auto) {
      html { scrollbar-width: auto; }
      ::-webkit-scrollbar { width: 8px; height: 8px; }
      ::-webkit-scrollbar-track { background: var(--scroll-track); }
      ::-webkit-scrollbar-thumb { background: var(--scroll-thumb); border-radius: 4px; }
    }

    html {
      container-type: scroll-state;
      scroll-behavior: smooth;
    }

    *, *::before, *::after { box-sizing: border-box; }

    body {
      margin: 0;
      font-family: var(--font-sans);
      background: var(--bg);
      color: var(--ink);
      font-size: 15px;
      line-height: 1.55;
      -webkit-font-smoothing: antialiased;
    }

    :target { scroll-margin-top: 72px; }

    a { color: inherit; }

    /* Compact single-row sticky navigation bar */
    .top-bar {
      position: sticky;
      top: 0;
      z-index: 20;
      height: 56px;
      background: var(--surface);
      border-bottom: 1px solid var(--border);
      transition: transform 180ms ease;
    }

    @container scroll-state((scrolled: bottom) and (scrollable: top)) {
      .top-bar { transform: translateY(-100%); }
    }

    .top-bar.is-hidden:not(:focus-within) {
      transform: translateY(-100%);
    }

    .top-bar:focus-within {
      transform: none;
    }

    .top-bar-inner {
      max-width: 1080px;
      height: 100%;
      margin: 0 auto;
      padding: 0 24px;
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 16px;
    }

    .brand {
      display: inline-flex;
      align-items: center;
      gap: 12px;
      text-decoration: none;
      font-weight: 600;
      font-size: 16px;
      letter-spacing: -0.02em;
    }

    .nav-links {
      display: flex;
      align-items: center;
      gap: 20px;
      font-size: 14px;
      color: var(--ink-muted);
    }

    .nav-links a {
      text-decoration: none;
      padding: 4px 0;
    }

    .nav-links a:hover,
    .nav-links a:focus-visible {
      color: var(--ink);
    }

    .ver-tag {
      font-family: var(--font-mono);
      font-size: 12px;
      padding: 4px 8px;
      border-radius: 6px;
      background: var(--surface-subtle);
      border: 1px solid var(--border);
      color: var(--ink);
    }

    .container {
      max-width: 1080px;
      margin: 0 auto;
      padding: 48px 24px 64px;
    }

    /* Two-column asymmetric hero */
    .hero {
      display: grid;
      grid-template-columns: minmax(0, 1.05fr) minmax(0, 0.95fr);
      gap: 48px;
      align-items: center;
      margin-bottom: 56px;
    }

    .hero-copy h1 {
      margin: 0 0 16px;
      font-size: clamp(32px, 4.2vw, 46px);
      font-weight: 600;
      line-height: 1.12;
      letter-spacing: -0.03em;
      color: var(--ink);
    }

    .hero-lead {
      margin: 0 0 24px;
      font-size: 16px;
      color: var(--ink-muted);
      max-width: 480px;
    }

    .hero-actions {
      display: flex;
      flex-wrap: wrap;
      align-items: center;
      gap: 12px;
      margin-bottom: 20px;
    }

    .btn {
      display: inline-flex;
      align-items: center;
      justify-content: center;
      gap: 8px;
      height: 44px;
      padding: 0 20px;
      border-radius: 8px;
      border: 1px solid var(--border-strong);
      background: var(--surface);
      color: var(--ink);
      text-decoration: none;
      font-family: var(--font-sans);
      font-size: 14px;
      font-weight: 600;
      cursor: pointer;
      transition: background-color 140ms ease, border-color 140ms ease;
    }

    .btn:hover {
      background: var(--surface-subtle);
    }

    .btn:focus-visible,
    button:focus-visible,
    summary:focus-visible {
      outline: 2px solid var(--accent);
      outline-offset: 2px;
    }

    .btn-primary {
      background: var(--accent);
      border-color: var(--accent);
      color: var(--accent-ink);
    }

    .btn-primary:hover {
      background: var(--accent-hover);
      border-color: var(--accent-hover);
    }

    .btn-sm {
      height: 36px;
      padding: 0 12px;
      font-size: 13px;
      border-radius: 6px;
    }

    .hero-meta {
      display: flex;
      flex-wrap: wrap;
      gap: 8px 20px;
      font-family: var(--font-mono);
      font-size: 12px;
      color: var(--ink-muted);
    }

    /* Authentic interactive hardware centerpiece (dark studio frame) */
    .stage-preview {
      color-scheme: dark;
      background: #10151b;
      border: 1px solid #263340;
      border-radius: 8px;
      padding: 16px;
      color: #eef2f6;
    }

    .stage-toolbar {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 12px;
      padding-bottom: 12px;
      margin-bottom: 12px;
      border-bottom: 1px solid #222e3a;
      flex-wrap: wrap;
    }

    .stage-id {
      display: inline-flex;
      align-items: center;
      gap: 8px;
      font-family: var(--font-mono);
      font-size: 12px;
      color: #cbd5e1;
    }

    .live-dot {
      width: 8px;
      height: 8px;
      border-radius: 50%;
      background: #10b981;
      flex-shrink: 0;
    }

    .mode-switch {
      display: inline-flex;
      gap: 4px;
      padding: 2px;
      border-radius: 6px;
      background: #0a0e12;
      border: 1px solid #222e3a;
    }

    .mode-btn {
      border: 0;
      background: transparent;
      color: #8e9ead;
      font-family: var(--font-mono);
      font-size: 11px;
      padding: 4px 8px;
      border-radius: 4px;
      cursor: pointer;
    }

    .mode-btn[aria-pressed="true"] {
      background: #1b252f;
      color: #f0f4f8;
    }

    .device-pair {
      display: grid;
      grid-template-columns: minmax(0, 1.55fr) minmax(0, 0.85fr);
      gap: 12px;
      align-items: stretch;
    }

    .mini-pc {
      background: #0b0f13;
      border: 1px solid #23303d;
      border-radius: 6px;
      padding: 12px;
      display: flex;
      flex-direction: column;
      gap: 8px;
    }

    .mini-bar {
      display: flex;
      align-items: center;
      justify-content: space-between;
      font-family: var(--font-mono);
      font-size: 11px;
      color: #8e9ead;
    }

    .mini-chip {
      color: #34d399;
      font-weight: 500;
    }

    .mini-feed {
      position: relative;
      height: 152px;
      border-radius: 6px;
      background: #141c24;
      border: 1px solid #253240;
      display: flex;
      align-items: center;
      justify-content: center;
      overflow: hidden;
    }

    .feed-frame {
      width: 100%;
      height: 100%;
      background: linear-gradient(155deg, #1b2834 0%, #121a22 55%, #0e161d 100%);
      display: flex;
      flex-direction: column;
      align-items: center;
      justify-content: center;
      gap: 8px;
      transition: width 180ms ease;
    }

    .stage-preview[data-orient="portrait"] .feed-frame {
      width: 84px;
      border-left: 1px solid #2a3948;
      border-right: 1px solid #2a3948;
    }

    .feed-badge {
      position: absolute;
      top: 8px;
      left: 8px;
      padding: 2px 6px;
      border-radius: 4px;
      background: rgba(11, 15, 19, 0.85);
      border: 1px solid #293847;
      font-family: var(--font-mono);
      font-size: 10px;
      color: #cbd5e1;
    }

    .mini-vu {
      display: grid;
      grid-template-columns: repeat(16, 1fr);
      gap: 3px;
      height: 8px;
    }

    .mini-vu span {
      border-radius: 1px;
      background: #1d2630;
    }

    .mini-vu span.on { background: #10b981; }
    .mini-vu span.warn { background: #d97706; }

    .mini-phone {
      background: #0b0f13;
      border: 1px solid #2a3846;
      border-radius: 8px;
      padding: 10px;
      display: flex;
      flex-direction: column;
      justify-content: space-between;
      gap: 8px;
    }

    .mini-phone-vf {
      flex: 1;
      min-height: 112px;
      border-radius: 6px;
      background: #141c24;
      border: 1px solid #253240;
      display: flex;
      align-items: center;
      justify-content: center;
      font-family: var(--font-mono);
      font-size: 11px;
      color: #9fb0c0;
    }

    .mini-phone-btns {
      display: grid;
      grid-template-columns: repeat(3, 1fr);
      gap: 4px;
    }

    .mini-phone-btns span {
      text-align: center;
      font-size: 10px;
      padding: 4px 2px;
      border-radius: 4px;
      background: #151e27;
      border: 1px solid #253240;
      color: #cbd5e1;
    }

    .stage-foot {
      margin-top: 12px;
      padding-top: 12px;
      border-top: 1px solid #222e3a;
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 12px;
      font-family: var(--font-mono);
      font-size: 11px;
      color: #8e9ead;
      flex-wrap: wrap;
    }

    /* Section headings */
    .section {
      margin-bottom: 48px;
    }

    .section-head {
      display: flex;
      align-items: baseline;
      justify-content: space-between;
      gap: 16px;
      margin-bottom: 20px;
      flex-wrap: wrap;
    }

    .section h2 {
      margin: 0;
      font-size: 22px;
      font-weight: 600;
      letter-spacing: -0.02em;
    }

    .section-note {
      font-size: 14px;
      color: var(--ink-muted);
      margin: 0;
    }

    /* Download cards */
    .dl-grid {
      display: grid;
      grid-template-columns: repeat(2, minmax(0, 1fr));
      gap: 20px;
    }

    .card {
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 8px;
      padding: 24px;
      display: flex;
      flex-direction: column;
      gap: 16px;
    }

    .card-top {
      display: flex;
      align-items: flex-start;
      justify-content: space-between;
      gap: 12px;
    }

    .card h3 {
      margin: 0 0 4px;
      font-size: 18px;
      font-weight: 600;
      letter-spacing: -0.015em;
    }

    .card-sub {
      margin: 0;
      font-size: 14px;
      color: var(--ink-muted);
    }

    .file-meta {
      font-family: var(--font-mono);
      font-size: 12px;
      color: var(--ink-muted);
      padding: 4px 8px;
      border-radius: 6px;
      background: var(--surface-subtle);
      border: 1px solid var(--border);
      white-space: nowrap;
    }

    .spec-list {
      margin: 0;
      padding: 0;
      list-style: none;
      display: flex;
      flex-direction: column;
      gap: 8px;
      font-size: 14px;
      color: var(--ink-muted);
    }

    .spec-list li {
      display: flex;
      align-items: baseline;
      gap: 8px;
    }

    .spec-list li::before {
      content: "";
      width: 6px;
      height: 6px;
      border-radius: 50%;
      background: var(--accent);
      flex-shrink: 0;
      transform: translateY(-2px);
    }

    .card-actions {
      display: flex;
      align-items: center;
      gap: 12px;
      margin-top: auto;
      padding-top: 4px;
    }

    /* Native details disclosure for SHA-256 checksums (content-first-noise-reduction + accordion) */
    details.checksum {
      border-top: 1px solid var(--border);
      padding-top: 12px;
    }

    details.checksum > summary {
      list-style: none;
      display: flex;
      align-items: center;
      gap: 8px;
      font-size: 13px;
      font-weight: 500;
      color: var(--ink-muted);
      cursor: pointer;
      user-select: none;
    }

    details.checksum > summary::-webkit-details-marker { display: none; }

    details.checksum > summary::before {
      content: "";
      inline-size: 12px;
      block-size: 12px;
      flex-shrink: 0;
      background-color: currentColor;
      -webkit-mask: url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 12 12'%3E%3Cpath d='M2.5 4.25 6 7.75l3.5-3.5' fill='none' stroke='%23000' stroke-width='1.6' stroke-linecap='round' stroke-linejoin='round'/%3E%3C/svg%3E") no-repeat center / contain;
      mask: url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 12 12'%3E%3Cpath d='M2.5 4.25 6 7.75l3.5-3.5' fill='none' stroke='%23000' stroke-width='1.6' stroke-linecap='round' stroke-linejoin='round'/%3E%3C/svg%3E") no-repeat center / contain;
      rotate: -90deg;
    }

    details.checksum[open] > summary::before {
      rotate: 0deg;
    }

    @media (prefers-reduced-motion: no-preference) {
      details.checksum > summary::before {
        transition: rotate 180ms ease;
      }
      details.checksum::details-content {
        transition: block-size 220ms ease, content-visibility 220ms ease;
        transition-behavior: allow-discrete;
      }
    }

    details.checksum::details-content {
      interpolate-size: allow-keywords;
      overflow: clip;
      contain: layout;
    }

    details.checksum:not([open])::details-content {
      block-size: 0;
    }

    .sha-panel {
      margin-top: 12px;
      padding: 12px;
      border-radius: 6px;
      background: var(--surface-subtle);
      border: 1px solid var(--border);
      display: flex;
      flex-direction: column;
      gap: 8px;
    }

    .sha-code {
      font-family: var(--font-mono);
      font-size: 11px;
      color: var(--ink);
      word-break: break-all;
      line-height: 1.45;
    }

    /* Setup flow strip (horizontal row) */
    .steps-grid {
      display: grid;
      grid-template-columns: repeat(3, minmax(0, 1fr));
      gap: 16px;
    }

    .step-item {
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 8px;
      padding: 20px;
    }

    .step-num {
      font-family: var(--font-mono);
      font-size: 12px;
      font-weight: 600;
      color: var(--accent);
      margin-bottom: 8px;
    }

    .step-item h3 {
      margin: 0 0 8px;
      font-size: 15px;
      font-weight: 600;
    }

    .step-item p {
      margin: 0;
      font-size: 14px;
      color: var(--ink-muted);
    }

    /* Technical specification table */
    .spec-table-wrap {
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 8px;
      overflow-x: auto;
    }

    table.specs {
      width: 100%;
      border-collapse: collapse;
      font-size: 14px;
      text-align: left;
    }

    table.specs th,
    table.specs td {
      padding: 12px 16px;
      border-bottom: 1px solid var(--border);
    }

    table.specs tr:last-child th,
    table.specs tr:last-child td {
      border-bottom: 0;
    }

    table.specs th {
      width: 240px;
      font-weight: 500;
      color: var(--ink-muted);
      background: var(--surface-subtle);
    }

    table.specs td {
      color: var(--ink);
    }

    .mono { font-family: var(--font-mono); font-size: 13px; }

    .notes-box {
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 8px;
      padding: 16px 20px;
      font-size: 14px;
      color: var(--ink-muted);
      display: flex;
      align-items: baseline;
      justify-content: space-between;
      gap: 16px;
      flex-wrap: wrap;
    }

    .notes-box strong { color: var(--ink); }

    footer {
      border-top: 1px solid var(--border);
      padding-top: 24px;
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 16px;
      flex-wrap: wrap;
      font-size: 13px;
      color: var(--ink-muted);
    }

    .foot-links {
      display: flex;
      gap: 20px;
      flex-wrap: wrap;
    }

    .foot-links a {
      text-decoration: none;
      border-bottom: 1px solid var(--border);
    }

    .foot-links a:hover {
      color: var(--ink);
      border-color: var(--ink);
    }

    @media (max-width: 860px) {
      .hero { grid-template-columns: 1fr; gap: 32px; }
      .dl-grid { grid-template-columns: 1fr; }
      .steps-grid { grid-template-columns: 1fr; }
      .nav-links a.hide-sm { display: none; }
    }

    @media (max-width: 520px) {
      .container { padding: 32px 16px 48px; }
      .device-pair { grid-template-columns: 1fr; }
      table.specs th { width: auto; }
    }
  </style>
</head>
<body>
  <header class="top-bar">
    <div class="top-bar-inner">
      <a class="brand" href="/">
        <svg width="28" height="28" viewBox="0 0 32 32" fill="none" aria-hidden="true">
          <rect x="1.5" y="1.5" width="29" height="29" rx="7.5" fill="#13181D" stroke="#26313B" stroke-width="1" />
          <circle cx="13.8" cy="16" r="6.3" stroke="#F3F6F8" stroke-width="2.1" />
          <circle cx="13.8" cy="16" r="2.2" fill="#10B981" />
          <path d="M 22.3 12.1 A 5.7 5.7 0 0 1 22.3 19.9" stroke="#10B981" stroke-width="1.9" stroke-linecap="round" />
          <path d="M 24.9 9.8 A 9 9 0 0 1 24.9 22.2" stroke="#10B981" stroke-opacity="0.48" stroke-width="1.7" stroke-linecap="round" />
        </svg>
        <span>CamSpeak</span>
      </a>
      <nav class="nav-links" aria-label="Primary navigation">
        <a href="#downloads">Downloads</a>
        <a href="#setup" class="hide-sm">Setup</a>
        <a href="#specs" class="hide-sm">Specifications</a>
        <a href="${GITHUB_REPO_URL}" rel="noopener">GitHub</a>
        <span class="ver-tag">v${ver}</span>
      </nav>
    </div>
  </header>

  <main class="container">
    <section class="hero">
      <div class="hero-copy">
        <h1>Use your Android phone as a native Windows 11 webcam and microphone.</h1>
        <p class="hero-lead">
          Pure Rust virtual camera and 48 kHz audio bridge over USB or local Wi-Fi.
          End-to-end encrypted with X25519 and ChaCha20-Poly1305, using 8.7 MB RAM while idle in your System Tray.
        </p>
        <div class="hero-actions">
          <a class="btn btn-primary" id="hero-win-cta" href="/download/windows">Download for Windows 11 (${winSize})</a>
          <a class="btn" id="hero-and-cta" href="/download/android">Download Android APK (${apkSize})</a>
        </div>
        <div class="hero-meta">
          <span>Release v${ver}</span>
          <span>${releasedDate}</span>
          <span>MIT Open Source</span>
          <span>Zero cloud relay</span>
        </div>
      </div>

      <!-- Interactive architectural preview of Windows 11 + Android link -->
      <div class="stage-preview" id="stage-preview" data-orient="landscape">
        <div class="stage-toolbar">
          <span class="stage-id"><span class="live-dot"></span><span id="stage-link-label">USB Tunnel · 1 ms · E2EE</span></span>
          <div class="mode-switch" role="group" aria-label="Preview mode controls">
            <button type="button" class="mode-btn" id="btn-mode-usb" aria-pressed="true">USB</button>
            <button type="button" class="mode-btn" id="btn-mode-wifi" aria-pressed="false">Wi-Fi</button>
            <button type="button" class="mode-btn" id="btn-orient-169" aria-pressed="true">16:9</button>
            <button type="button" class="mode-btn" id="btn-orient-916" aria-pressed="false">9:16</button>
          </div>
        </div>

        <div class="device-pair">
          <div class="mini-pc">
            <div class="mini-bar">
              <span class="mini-chip">Windows 11 FrameServer</span>
              <span id="mini-res">1920x1080 · 30 fps</span>
            </div>
            <div class="mini-feed">
              <span class="feed-badge">E2EE X25519</span>
              <div class="feed-frame">
                <svg width="36" height="36" viewBox="0 0 32 32" fill="none" aria-hidden="true">
                  <circle cx="13.8" cy="16" r="6.3" stroke="#F3F6F8" stroke-width="2" />
                  <circle cx="13.8" cy="16" r="2.2" fill="#10B981" />
                  <path d="M 22.3 12.1 A 5.7 5.7 0 0 1 22.3 19.9" stroke="#10B981" stroke-width="1.8" stroke-linecap="round" />
                </svg>
                <span style="font-family:var(--font-mono);font-size:11px;color:#9fb0c0;" id="mini-orient-lbl">Horizontal 16:9</span>
              </div>
            </div>
            <div class="mini-vu" aria-label="Simulated microphone level meter">
              <span class="on"></span><span class="on"></span><span class="on"></span><span class="on"></span>
              <span class="on"></span><span class="on"></span><span class="on"></span><span class="on"></span>
              <span class="on"></span><span class="on"></span><span class="warn"></span><span></span>
              <span></span><span></span><span></span><span></span>
            </div>
          </div>

          <div class="mini-phone">
            <div class="mini-bar">
              <span>Android</span>
              <span class="mini-chip" id="mini-phone-mode">USB</span>
            </div>
            <div class="mini-phone-vf" id="mini-phone-vf">16:9 Live</div>
            <div class="mini-phone-btns">
              <span>Switch</span>
              <span>Cam: On</span>
              <span>Mic: On</span>
            </div>
          </div>
        </div>

        <div class="stage-foot">
          <span>Google Meet · Zoom · Discord · OBS</span>
          <span>Tray idle: 8.7 MB RAM · 0.0% CPU</span>
        </div>
      </div>
    </section>

    <section class="section" id="downloads">
      <div class="section-head">
        <h2>Downloads</h2>
        <p class="section-note">Served over HTTPS through Cloudflare with verified SHA-256 digests.</p>
      </div>

      <div class="dl-grid">
        <article class="card">
          <div class="card-top">
            <div>
              <h3>Windows 11 x64 Installer</h3>
              <p class="card-sub">${winName}</p>
            </div>
            <span class="file-meta">${winSize}</span>
          </div>
          <ul class="spec-list">
            <li>Registers native Windows 11 FrameServer virtual camera COM driver</li>
            <li>Bundles WHQL-signed VB-CABLE 48 kHz virtual microphone and ADB tools</li>
            <li>Suspends WebView2 when hidden to System Tray for 8.7 MB idle RAM</li>
          </ul>
          <div class="card-actions">
            <a class="btn btn-primary" href="/download/windows">Download Windows installer</a>
          </div>
          <details class="checksum">
            <summary>Verify SHA-256 checksum</summary>
            <div class="sha-panel">
              <div class="sha-code" id="sha-win">${winSha}</div>
              <div>
                <button type="button" class="btn btn-sm" data-copy="sha-win">Copy SHA-256</button>
              </div>
            </div>
          </details>
        </article>

        <article class="card">
          <div class="card-top">
            <div>
              <h3>Android Universal APK</h3>
              <p class="card-sub">${apkName}</p>
            </div>
            <span class="file-meta">${apkSize}</span>
          </div>
          <ul class="spec-list">
            <li>Supports Android 8.0+ across arm64-v8a, armeabi-v7a, and x86_64 devices</li>
            <li>Auto-detects USB cable tunnel or pairs once over Wi-Fi with QR code</li>
            <li>Adaptive 9:16 vertical and 16:9 horizontal preview with front and back switch</li>
          </ul>
          <div class="card-actions">
            <a class="btn" href="/download/android">Download Android APK</a>
          </div>
          <details class="checksum">
            <summary>Verify SHA-256 checksum</summary>
            <div class="sha-panel">
              <div class="sha-code" id="sha-apk">${apkSha}</div>
              <div>
                <button type="button" class="btn btn-sm" data-copy="sha-apk">Copy SHA-256</button>
              </div>
            </div>
          </details>
        </article>
      </div>
    </section>

    <section class="section" id="setup">
      <div class="section-head">
        <h2>Three-step setup</h2>
        <p class="section-note">Pair once. After that, opening a video call wakes your camera automatically.</p>
      </div>
      <div class="steps-grid">
        <div class="step-item">
          <div class="step-num">01</div>
          <h3>Install on Windows 11</h3>
          <p>Run the installer once. It stops older instances cleanly, registers CamSpeak Camera, sets up VB-CABLE, and enables quiet tray startup.</p>
        </div>
        <div class="step-item">
          <div class="step-num">02</div>
          <h3>Install on Android</h3>
          <p>Open the APK on your phone, allow camera and microphone permissions, and connect over USB or scan the Wi-Fi pairing QR code.</p>
        </div>
        <div class="step-item">
          <div class="step-num">03</div>
          <h3>Join any meeting</h3>
          <p>Select CamSpeak Camera and CABLE Output in Google Meet, Zoom, Discord, or OBS. Your phone reconnects over USB or Wi-Fi automatically.</p>
        </div>
      </div>
    </section>

    <section class="section" id="specs">
      <div class="section-head">
        <h2>Technical details</h2>
        <p class="section-note">Verified hardware benchmarks and security design.</p>
      </div>
      <div class="spec-table-wrap">
        <table class="specs">
          <tbody>
            <tr>
              <th scope="row">Transport and latency</th>
              <td>USB ADB reverse tunnel (<span class="mono">1 to 2 ms</span>) and local Wi-Fi LAN (<span class="mono">4 to 5 ms</span>)</td>
            </tr>
            <tr>
              <th scope="row">Encryption</th>
              <td>Ephemeral <span class="mono">X25519</span> handshake, <span class="mono">HKDF-SHA256</span>, 6-digit PIN mutual HMAC, and <span class="mono">ChaCha20-Poly1305</span> AEAD per packet</td>
            </tr>
            <tr>
              <th scope="row">Video pipeline</th>
              <td>Hardware Android MediaCodec H.264 to native Windows 11 Media Foundation FrameServer virtual camera (dynamic supported resolutions)</td>
            </tr>
            <tr>
              <th scope="row">Audio pipeline</th>
              <td>48 kHz mono PCM with Android acoustic echo cancellation, noise suppression, adaptive jitter buffer, and WASAPI output</td>
            </tr>
            <tr>
              <th scope="row">Desktop footprint</th>
              <td><span class="mono">8.7 MB</span> private RAM and <span class="mono">0.0%</span> CPU idle in System Tray with lazy WebView2 process suspension</td>
            </tr>
          </tbody>
        </table>
      </div>
    </section>

    <section class="section">
      <div class="notes-box">
        <div><strong>What is new in v${ver}:</strong> ${releaseNotes}</div>
        <a href="${GITHUB_REPO_URL}/releases/tag/v${ver}" rel="noopener">Release notes on GitHub</a>
      </div>
    </section>

    <footer>
      <span>CamSpeak v${ver} · MIT License · Local network only</span>
      <div class="foot-links">
        <a href="${GITHUB_REPO_URL}" rel="noopener">GitHub repository</a>
        <a href="/latest.json">Manifest JSON</a>
        <a href="/download/windows">Windows .exe</a>
        <a href="/download/android">Android .apk</a>
      </div>
    </footer>
  </main>

  <script>
    (() => {
      // Promote Android APK to primary filled button automatically when visited on an Android phone.
      if (/Android/i.test(navigator.userAgent)) {
        const winCta = document.getElementById("hero-win-cta");
        const andCta = document.getElementById("hero-and-cta");
        if (winCta && andCta) {
          winCta.classList.remove("btn-primary");
          andCta.classList.add("btn-primary");
          andCta.parentElement.prepend(andCta);
        }
      }

      // Interactive USB / Wi-Fi and 16:9 / 9:16 architectural preview toggles.
      const stage = document.getElementById("stage-preview");
      const linkLabel = document.getElementById("stage-link-label");
      const phoneMode = document.getElementById("mini-phone-mode");
      const miniRes = document.getElementById("mini-res");
      const orientLbl = document.getElementById("mini-orient-lbl");
      const phoneVf = document.getElementById("mini-phone-vf");
      const bUsb = document.getElementById("btn-mode-usb");
      const bWifi = document.getElementById("btn-mode-wifi");
      const b169 = document.getElementById("btn-orient-169");
      const b916 = document.getElementById("btn-orient-916");

      let transport = "usb";
      let orient = "landscape";

      function syncPreview() {
        const isUsb = transport === "usb";
        const isPort = orient === "portrait";
        bUsb.setAttribute("aria-pressed", String(isUsb));
        bWifi.setAttribute("aria-pressed", String(!isUsb));
        b169.setAttribute("aria-pressed", String(!isPort));
        b916.setAttribute("aria-pressed", String(isPort));
        stage.dataset.orient = orient;
        linkLabel.textContent = isUsb ? "USB Tunnel · 1 ms · E2EE" : "Wi-Fi LAN · 4 ms · E2EE";
        phoneMode.textContent = isUsb ? "USB" : "Wi-Fi";
        miniRes.textContent = isPort ? "1080x1920 · 30 fps" : "1920x1080 · 30 fps";
        orientLbl.textContent = isPort ? "Vertical 9:16" : "Horizontal 16:9";
        phoneVf.textContent = isPort ? "9:16 Vertical" : "16:9 Live";
      }

      bUsb?.addEventListener("click", () => { transport = "usb"; syncPreview(); });
      bWifi?.addEventListener("click", () => { transport = "wifi"; syncPreview(); });
      b169?.addEventListener("click", () => { orient = "landscape"; syncPreview(); });
      b916?.addEventListener("click", () => { orient = "portrait"; syncPreview(); });

      // Copy SHA-256 digest buttons inside expandable checksum disclosures.
      for (const btn of document.querySelectorAll("[data-copy]")) {
        btn.addEventListener("click", async () => {
          const target = document.getElementById(btn.dataset.copy);
          if (!target) return;
          try {
            await navigator.clipboard.writeText(target.textContent.trim());
            const prev = btn.textContent;
            btn.textContent = "Copied";
            setTimeout(() => { btn.textContent = prev; }, 1600);
          } catch {}
        });
      }

      // Fallback scroll-hide header when CSS scroll-state container queries are unavailable.
      if (!CSS.supports("container-type", "scroll-state")) {
        const bar = document.querySelector(".top-bar");
        let lastY = scrollY;
        addEventListener("scroll", () => {
          const y = Math.max(0, Math.min(scrollY, document.documentElement.scrollHeight - innerHeight));
          if (y === lastY) return;
          bar?.classList.toggle("is-hidden", y > lastY && y > bar.offsetHeight);
          lastY = y;
        }, { passive: true });
      }
    })();
  </script>
</body>
</html>`;
}

export default {
  async fetch(request) {
    const url = new URL(request.url);
    const method = request.method.toUpperCase();

    if (method !== "GET" && method !== "HEAD") {
      return new Response("Method Not Allowed", {
        status: 405,
        headers: securityHeaders({ Allow: "GET, HEAD" }),
      });
    }

    const fresh = url.searchParams.get("fresh") === "1";

    try {
      if (url.pathname === "/health") {
        return new Response(JSON.stringify({ ok: true, service: "camspeak-releases" }), {
          headers: securityHeaders({ "Content-Type": "application/json; charset=utf-8" }),
        });
      }

      const manifest = await fetchUpstreamManifest(url.origin, fresh);

      if (url.pathname === "/latest.json") {
        return new Response(JSON.stringify(publicManifest(manifest), null, 2), {
          headers: securityHeaders({
            "Content-Type": "application/json; charset=utf-8",
            "Cache-Control": fresh ? "no-store" : `public, max-age=${MANIFEST_TTL_SECONDS}`,
          }),
        });
      }

      if (url.pathname === "/download/windows") {
        return await streamArtifact(manifest.windows, method === "HEAD");
      }

      if (url.pathname === "/download/android") {
        return await streamArtifact(manifest.android, method === "HEAD");
      }

      if (url.pathname === "/" || url.pathname === "/index.html") {
        return new Response(method === "HEAD" ? null : renderLandingPage(manifest), {
          headers: securityHeaders({
            "Content-Type": "text/html; charset=utf-8",
            "Cache-Control": `public, max-age=${MANIFEST_TTL_SECONDS}`,
          }),
        });
      }

      return new Response("Not Found", {
        status: 404,
        headers: securityHeaders({ "Content-Type": "text/plain; charset=utf-8" }),
      });
    } catch (err) {
      console.error(JSON.stringify({ event: "worker_error", path: url.pathname, error: String(err) }));
      return new Response(
        JSON.stringify({ error: "Failed to load CamSpeak release metadata", detail: String(err) }),
        {
          status: 502,
          headers: securityHeaders({ "Content-Type": "application/json; charset=utf-8" }),
        },
      );
    }
  },
};
