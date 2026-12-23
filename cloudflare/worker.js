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

function decodeXmlEntities(str) {
  return String(str ?? "")
    .replaceAll("&lt;", "<")
    .replaceAll("&gt;", ">")
    .replaceAll("&quot;", '"')
    .replaceAll("&#39;", "'")
    .replaceAll("&apos;", "'")
    .replaceAll("&amp;", "&");
}

function atomContentToNotes(rawContent) {
  const decoded = decodeXmlEntities(rawContent);
  return decoded
    .replace(/<li[^>]*>/gi, "\n- ")
    .replace(/<\/li>/gi, "")
    .replace(/<br\s*\/?>/gi, "\n")
    .replace(/<\/p>/gi, "\n")
    .replace(/<[^>]+>/g, "")
    .split("\n")
    .map((line) => line.replace(/\s+/g, " ").trim())
    .filter(Boolean)
    .join("\n")
    .trim();
}

/**
 * Fetches release timestamp and bullet notes from GitHub's public Atom feed,
 * which is not subject to the unauthenticated api.github.com 60 req/hr limit.
 */
async function fetchFallbackReleaseMetadata(tag) {
  try {
    const atomResp = await fetch(`https://github.com/${GITHUB_REPO}/releases.atom`, {
      headers: { "User-Agent": "CamSpeak-Cloudflare-Worker/1.0" },
      redirect: "follow",
    });
    if (!atomResp.ok) {
      return { released_at: "", notes: "" };
    }
    const xml = await atomResp.text();
    const entries = [...xml.matchAll(/<entry>([\s\S]*?)<\/entry>/gi)].map((m) => m[1]);
    if (entries.length === 0) {
      return { released_at: "", notes: "" };
    }
    const matched =
      entries.find((entry) => entry.includes(`/releases/tag/${tag}`) || entry.includes(`/${tag}</id>`)) ||
      entries[0];
    const updatedMatch = matched.match(/<updated>([^<]+)<\/updated>/i);
    const contentMatch = matched.match(/<content[^>]*>([\s\S]*?)<\/content>/i);
    return {
      released_at: updatedMatch ? updatedMatch[1].trim() : "",
      notes: contentMatch ? atomContentToNotes(contentMatch[1]) : "",
    };
  } catch {
    return { released_at: "", notes: "" };
  }
}

/**
 * Fallback manifest builder using GitHub Releases CDN directly (`checksums.json`
 * plus Atom feed metadata) when api.github.com returns HTTP 403/429.
 */
async function fetchManifestFromReleaseAssets(origin) {
  const csResp = await fetch(
    `https://github.com/${GITHUB_REPO}/releases/latest/download/checksums.json`,
    {
      headers: { "User-Agent": "CamSpeak-Cloudflare-Worker/1.0" },
      redirect: "follow",
    },
  );
  if (!csResp.ok) {
    throw new Error(`GitHub Releases checksums.json returned HTTP ${csResp.status}`);
  }
  const checksums = await csResp.json();
  const version = String(checksums.version || "").replace(/^v/i, "").trim();
  if (!version) {
    throw new Error("checksums.json missing version field");
  }
  const tag = `v${version}`;
  const meta = await fetchFallbackReleaseMetadata(tag);

  const normalizeEntry = (entry, routePath) => {
    if (!entry?.filename) return null;
    const sha256 =
      entry.sha256 && /^[a-f0-9]{64}$/i.test(entry.sha256)
        ? entry.sha256.toLowerCase()
        : "";
    return {
      url: `${origin}${routePath}`,
      upstream_url: `https://github.com/${GITHUB_REPO}/releases/download/${tag}/${entry.filename}`,
      sha256,
      size_bytes: Number(entry.size_bytes) || 0,
      filename: entry.filename,
    };
  };

  return {
    version,
    released_at: meta.released_at,
    notes: meta.notes,
    windows: normalizeEntry(checksums.windows, "/download/windows"),
    android: normalizeEntry(checksums.android, "/download/android"),
  };
}

/**
 * Fetches latest GitHub Release metadata and merges SHA-256 digests from checksums.json
 * (or GitHub's native asset.digest field as fallback). Falls back to GitHub Releases CDN
 * checksums.json + Atom feed when api.github.com rate-limits shared Worker IPs.
 */
async function fetchUpstreamManifest(origin, fresh = false, env = {}) {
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
  if (env?.GITHUB_TOKEN) {
    ghHeaders["Authorization"] = `Bearer ${env.GITHUB_TOKEN}`;
  }

  let manifest = null;
  const relResp = await fetch(GITHUB_API_LATEST, { headers: ghHeaders });
  if (!relResp.ok) {
    console.warn(JSON.stringify({ event: "github_api_fallback", status: relResp.status }));
    manifest = await fetchManifestFromReleaseAssets(origin);
  } else {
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
    manifest = {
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
  }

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
  const winName = escapeHtml(manifest?.windows?.filename || `CamSpeak-Setup-${ver}.exe`);
  const winSize = formatBytes(manifest?.windows?.size_bytes);
  const winSha = escapeHtml(manifest?.windows?.sha256 || "Pending");
  const apkName = escapeHtml(manifest?.android?.filename || `CamSpeak-Android-${ver}.apk`);
  const apkSize = formatBytes(manifest?.android?.size_bytes);
  const apkSha = escapeHtml(manifest?.android?.sha256 || "Pending");
  const rawNotes = String(manifest?.notes || "").trim();
  const improvements = rawNotes
    ? rawNotes
        .split(/(?:\r?\n|[.;])\s+/)
        .map((s) => s.replace(/^[-*•\s]+/, "").trim())
        .filter((s) => s.length > 6)
        .slice(0, 3)
    : [
        "Go to download page button inside PC Settings",
        "Adaptive 9:16 vertical viewfinder on Android",
        "Zero-prompt background upgrade installer on Windows 11",
      ];

  const improvementItems = improvements
    .map((line) => `<li>${escapeHtml(line)}</li>`)
    .join("");

  return `<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <meta name="color-scheme" content="light dark" />
  <title>CamSpeak — Phone to Windows 11 Webcam &amp; Mic</title>
  <meta name="description" content="Minimal, encrypted Android webcam and microphone bridge for Windows 11." />
  <link rel="preconnect" href="https://fonts.googleapis.com" />
  <link rel="preconnect" href="https://fonts.gstatic.com" crossorigin />
  <link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=JetBrains+Mono:wght@400;500;600&family=Plus+Jakarta+Sans:wght@400;500;600;700&display=swap" />
  <link rel="icon" type="image/svg+xml" href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 512 512' fill='none'%3E%3Crect x='24' y='24' width='464' height='464' rx='112' fill='%2313181D'/%3E%3Crect x='25.5' y='25.5' width='461' height='461' rx='110.5' stroke='%23242E38' stroke-width='3'/%3E%3Ccircle cx='222' cy='256' r='104' stroke='%23F3F6F8' stroke-width='28'/%3E%3Ccircle cx='222' cy='256' r='34' fill='%2310B981'/%3E%3Ccircle cx='211' cy='245' r='8' fill='%23A7F3D0'/%3E%3Cpath d='M 358 192 A 92 92 0 0 1 358 320' stroke='%2310B981' stroke-width='24' stroke-linecap='round'/%3E%3Cpath d='M 398 156 A 144 144 0 0 1 398 356' stroke='%2310B981' stroke-opacity='0.45' stroke-width='22' stroke-linecap='round'/%3E%3C/svg%3E" />
  <style>
    /* Warm obsidian & ivory palette — strictly zero blue and zero purple hues.
       Accent triad: Signal Emerald (#10b981), Amber Gold (#f59e0b), Terracotta Coral (#f97316). */
    :root {
      --bg-light: #f8f6f1;
      --surface-light: #ffffff;
      --surface-2-light: #f1ede4;
      --border-light: #e2dcd0;
      --border-hi-light: #cdc5b6;
      --ink-light: #161513;
      --muted-light: #635d54;
      --emerald-light: #059669;
      --emerald-hover-light: #047857;
      --emerald-ink-light: #ffffff;
      --amber-light: #d97706;
      --coral-light: #ea580c;
      --scroll-track-light: #efebe2;
      --scroll-thumb-light: #bfb6a6;

      --bg-dark: #0c0b0a;
      --surface-dark: #141311;
      --surface-2-dark: #1d1b18;
      --border-dark: #2c2924;
      --border-hi-dark: #3e3932;
      --ink-dark: #f5f2eb;
      --muted-dark: #9e9689;
      --emerald-dark: #10b981;
      --emerald-hover-dark: #059669;
      --emerald-ink-dark: #061b13;
      --amber-dark: #f59e0b;
      --coral-dark: #f97316;
      --scroll-track-dark: #141311;
      --scroll-thumb-dark: #454038;

      --bg: var(--bg-light);
      --surface: var(--surface-light);
      --surface-2: var(--surface-2-light);
      --border: var(--border-light);
      --border-hi: var(--border-hi-light);
      --ink: var(--ink-light);
      --muted: var(--muted-light);
      --emerald: var(--emerald-light);
      --emerald-hover: var(--emerald-hover-light);
      --emerald-ink: var(--emerald-ink-light);
      --amber: var(--amber-light);
      --coral: var(--coral-light);
      --scroll-track: var(--scroll-track-light);
      --scroll-thumb: var(--scroll-thumb-light);

      color-scheme: light dark;
      accent-color: var(--emerald);
      scrollbar-color: var(--scroll-thumb) var(--scroll-track);
      scrollbar-width: thin;

      --font-sans: "Plus Jakarta Sans", -apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif;
      --font-mono: "JetBrains Mono", ui-monospace, Consolas, monospace;
    }

    @media (prefers-color-scheme: dark) {
      :root {
        --bg: var(--bg-dark);
        --surface: var(--surface-dark);
        --surface-2: var(--surface-2-dark);
        --border: var(--border-dark);
        --border-hi: var(--border-hi-dark);
        --ink: var(--ink-dark);
        --muted: var(--muted-dark);
        --emerald: var(--emerald-dark);
        --emerald-hover: var(--emerald-hover-dark);
        --emerald-ink: var(--emerald-ink-dark);
        --amber: var(--amber-dark);
        --coral: var(--coral-dark);
        --scroll-track: var(--scroll-track-dark);
        --scroll-thumb: var(--scroll-thumb-dark);
      }
    }

    @supports (color: light-dark(white, black)) {
      :root {
        --bg: light-dark(var(--bg-light), var(--bg-dark));
        --surface: light-dark(var(--surface-light), var(--surface-dark));
        --surface-2: light-dark(var(--surface-2-light), var(--surface-2-dark));
        --border: light-dark(var(--border-light), var(--border-dark));
        --border-hi: light-dark(var(--border-hi-light), var(--border-hi-dark));
        --ink: light-dark(var(--ink-light), var(--ink-dark));
        --muted: light-dark(var(--muted-light), var(--muted-dark));
        --emerald: light-dark(var(--emerald-light), var(--emerald-dark));
        --emerald-hover: light-dark(var(--emerald-hover-light), var(--emerald-hover-dark));
        --emerald-ink: light-dark(var(--emerald-ink-light), var(--emerald-ink-dark));
        --amber: light-dark(var(--amber-light), var(--amber-dark));
        --coral: light-dark(var(--coral-light), var(--coral-dark));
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

    *, *::before, *::after { box-sizing: border-box; }

    body {
      margin: 0;
      font-family: var(--font-sans);
      background: var(--bg);
      color: var(--ink);
      font-size: 15px;
      line-height: 1.5;
      -webkit-font-smoothing: antialiased;
    }

    a { color: inherit; }

    /* Minimal single-row header */
    .topbar {
      max-width: 1040px;
      margin: 0 auto;
      padding: 20px 24px;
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
      font-size: 16px;
      font-weight: 600;
      letter-spacing: -0.02em;
    }

    .top-right {
      display: flex;
      align-items: center;
      gap: 16px;
      font-size: 14px;
      color: var(--muted);
    }

    .top-right a {
      text-decoration: none;
    }

    .top-right a:hover,
    .top-right a:focus-visible {
      color: var(--ink);
    }

    .ver-pill {
      font-family: var(--font-mono);
      font-size: 12px;
      font-weight: 500;
      padding: 4px 8px;
      border-radius: 6px;
      background: var(--surface);
      border: 1px solid var(--border);
      color: var(--emerald);
    }

    /* Warm color top hairline bar (emerald -> amber -> coral, zero blue/purple) */
    .accent-bar {
      height: 3px;
      background: linear-gradient(90deg, var(--emerald) 0%, var(--amber) 55%, var(--coral) 100%);
    }

    .wrap {
      max-width: 1040px;
      margin: 0 auto;
      padding: 24px 24px 56px;
      display: flex;
      flex-direction: column;
      gap: 40px;
    }

    /* Asymmetric Hero: Left clean CTA, Right live warm motion stage */
    .hero {
      display: grid;
      grid-template-columns: minmax(0, 0.95fr) minmax(0, 1.05fr);
      gap: 40px;
      align-items: center;
    }

    .hero h1 {
      margin: 0 0 12px;
      font-size: clamp(32px, 4.4vw, 48px);
      font-weight: 600;
      line-height: 1.08;
      letter-spacing: -0.03em;
    }

    .hero h1 .hl { color: var(--emerald); }

    .hero-sub {
      margin: 0 0 24px;
      font-size: 16px;
      color: var(--muted);
      max-width: 420px;
    }

    .cta-row {
      display: flex;
      flex-wrap: wrap;
      gap: 12px;
      margin-bottom: 16px;
    }

    .btn {
      display: inline-flex;
      align-items: center;
      justify-content: center;
      gap: 8px;
      height: 44px;
      padding: 0 20px;
      border-radius: 8px;
      border: 1px solid var(--border-hi);
      background: var(--surface);
      color: var(--ink);
      text-decoration: none;
      font-family: var(--font-sans);
      font-size: 14px;
      font-weight: 600;
      cursor: pointer;
      transition: background-color 140ms ease, border-color 140ms ease;
    }

    .btn:hover { background: var(--surface-2); }

    .btn:focus-visible,
    button:focus-visible,
    summary:focus-visible {
      outline: 2px solid var(--emerald);
      outline-offset: 2px;
    }

    .btn-primary {
      background: var(--emerald);
      border-color: var(--emerald);
      color: var(--emerald-ink);
    }

    .btn-primary:hover {
      background: var(--emerald-hover);
      border-color: var(--emerald-hover);
    }

    .btn-size {
      font-family: var(--font-mono);
      font-size: 12px;
      opacity: 0.82;
      font-weight: 500;
    }

    /* Compact expandable SHA-256 verification right under hero CTA */
    details.sha-mini {
      margin-top: 4px;
    }

    details.sha-mini > summary {
      list-style: none;
      display: inline-flex;
      align-items: center;
      gap: 8px;
      font-family: var(--font-mono);
      font-size: 12px;
      color: var(--muted);
      cursor: pointer;
      user-select: none;
    }

    details.sha-mini > summary::-webkit-details-marker { display: none; }

    details.sha-mini > summary::before {
      content: "";
      inline-size: 10px;
      block-size: 10px;
      background-color: currentColor;
      -webkit-mask: url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 12 12'%3E%3Cpath d='M2.5 4.25 6 7.75l3.5-3.5' fill='none' stroke='%23000' stroke-width='1.8' stroke-linecap='round' stroke-linejoin='round'/%3E%3C/svg%3E") no-repeat center / contain;
      mask: url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 12 12'%3E%3Cpath d='M2.5 4.25 6 7.75l3.5-3.5' fill='none' stroke='%23000' stroke-width='1.8' stroke-linecap='round' stroke-linejoin='round'/%3E%3C/svg%3E") no-repeat center / contain;
      rotate: -90deg;
    }

    details.sha-mini[open] > summary::before { rotate: 0deg; }

    @media (prefers-reduced-motion: no-preference) {
      details.sha-mini > summary::before { transition: rotate 160ms ease; }
      details.sha-mini::details-content {
        transition: block-size 200ms ease, content-visibility 200ms ease;
        transition-behavior: allow-discrete;
      }
    }

    details.sha-mini::details-content {
      interpolate-size: allow-keywords;
      overflow: clip;
      contain: layout;
    }

    details.sha-mini:not([open])::details-content { block-size: 0; }

    .sha-grid {
      margin-top: 12px;
      padding: 12px;
      border-radius: 8px;
      background: var(--surface);
      border: 1px solid var(--border);
      display: flex;
      flex-direction: column;
      gap: 8px;
      font-family: var(--font-mono);
      font-size: 11px;
    }

    .sha-row {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 12px;
    }

    .sha-val {
      color: var(--muted);
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
    }

    .copy-btn {
      flex-shrink: 0;
      padding: 4px 8px;
      border-radius: 4px;
      border: 1px solid var(--border-hi);
      background: var(--surface-2);
      color: var(--ink);
      font-family: var(--font-mono);
      font-size: 11px;
      cursor: pointer;
    }

    /* ================= LIVE MOTION GRAPHICS STAGE (WARM DARK STUDIO) ================= */
    .motion-stage {
      color-scheme: dark;
      background: #131210;
      border: 1px solid #2e2a25;
      border-radius: 8px;
      padding: 16px;
      color: #f5f2eb;
      position: relative;
      overflow: hidden;
    }

    .stage-top {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 8px;
      margin-bottom: 16px;
      flex-wrap: wrap;
    }

    .stage-status {
      display: inline-flex;
      align-items: center;
      gap: 8px;
      font-family: var(--font-mono);
      font-size: 12px;
      color: #e6e0d5;
    }

    .live-dot {
      width: 8px;
      height: 8px;
      border-radius: 50%;
      background: #10b981;
    }

    .stage-controls {
      display: inline-flex;
      align-items: center;
      gap: 6px;
    }

    .seg-group {
      display: inline-flex;
      padding: 2px;
      border-radius: 6px;
      background: #0c0b0a;
      border: 1px solid #2b2722;
      gap: 2px;
    }

    .seg-btn {
      border: 0;
      background: transparent;
      color: #9e9689;
      font-family: var(--font-mono);
      font-size: 11px;
      padding: 4px 8px;
      border-radius: 4px;
      cursor: pointer;
    }

    .seg-btn[aria-pressed="true"] {
      background: #23201c;
      color: #f5f2eb;
    }

    .motion-toggle {
      border: 1px solid #2e2a25;
      background: #1b1916;
      color: #c9c1b4;
      font-family: var(--font-mono);
      font-size: 11px;
      padding: 4px 8px;
      border-radius: 6px;
      cursor: pointer;
    }

    .stage-svg {
      display: block;
      width: 100%;
      height: auto;
    }

    /* Compositor-friendly CSS motion graphics (opt-in via prefers-reduced-motion: no-preference) */
    @keyframes packetFlow {
      0% { transform: translateX(0px); opacity: 0; }
      15% { opacity: 1; }
      85% { opacity: 1; }
      100% { transform: translateX(96px); opacity: 0; }
    }

    @keyframes ringBreath {
      0%, 100% { transform: scale(1); opacity: 0.72; }
      50% { transform: scale(1.16); opacity: 0.22; }
    }

    @keyframes barWave {
      0%, 100% { transform: scaleY(0.32); }
      50% { transform: scaleY(1); }
    }

    .pkt, .ring-pulse, .wave-bar {
      transform-box: fill-box;
      transform-origin: center;
    }

    .wave-bar {
      transform-origin: center bottom;
    }

    @media (prefers-reduced-motion: no-preference) {
      .motion-stage:not([data-paused="true"]) .pkt-1 { animation: packetFlow 1.8s linear infinite; }
      .motion-stage:not([data-paused="true"]) .pkt-2 { animation: packetFlow 1.8s linear 0.6s infinite; }
      .motion-stage:not([data-paused="true"]) .pkt-3 { animation: packetFlow 1.8s linear 1.2s infinite; }
      .motion-stage:not([data-paused="true"]) .ring-pulse { animation: ringBreath 2.6s ease-in-out infinite; }
      .motion-stage:not([data-paused="true"]) .w1 { animation: barWave 1.1s ease-in-out 0.00s infinite; }
      .motion-stage:not([data-paused="true"]) .w2 { animation: barWave 0.9s ease-in-out 0.15s infinite; }
      .motion-stage:not([data-paused="true"]) .w3 { animation: barWave 1.2s ease-in-out 0.30s infinite; }
      .motion-stage:not([data-paused="true"]) .w4 { animation: barWave 0.85s ease-in-out 0.10s infinite; }
      .motion-stage:not([data-paused="true"]) .w5 { animation: barWave 1.05s ease-in-out 0.25s infinite; }
      .motion-stage:not([data-paused="true"]) .w6 { animation: barWave 0.95s ease-in-out 0.40s infinite; }
      .motion-stage:not([data-paused="true"]) .w7 { animation: barWave 1.15s ease-in-out 0.20s infinite; }
    }

    /* ================= LOWER BAND: RESOURCE BENCHMARK + v1.0.4 IMPROVEMENTS ================= */
    .lower-grid {
      display: grid;
      grid-template-columns: minmax(0, 1.2fr) minmax(0, 0.8fr);
      gap: 20px;
      align-items: stretch;
    }

    .panel {
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 8px;
      padding: 20px 24px;
      display: flex;
      flex-direction: column;
      gap: 16px;
    }

    .panel-head {
      display: flex;
      align-items: baseline;
      justify-content: space-between;
      gap: 12px;
    }

    .panel h2 {
      margin: 0;
      font-size: 16px;
      font-weight: 600;
      letter-spacing: -0.015em;
    }

    .panel-tag {
      font-family: var(--font-mono);
      font-size: 11px;
      color: var(--muted);
    }

    /* Resource Benchmark Bars */
    .bench-list {
      display: flex;
      flex-direction: column;
      gap: 14px;
    }

    .bench-row {
      display: flex;
      flex-direction: column;
      gap: 6px;
    }

    .bench-top {
      display: flex;
      align-items: baseline;
      justify-content: space-between;
      gap: 12px;
      font-size: 13px;
    }

    .bench-name {
      font-weight: 500;
      color: var(--ink);
    }

    .bench-nums {
      font-family: var(--font-mono);
      font-size: 12px;
      color: var(--muted);
    }

    .bench-nums strong {
      color: var(--ink);
      font-weight: 600;
    }

    .bar-track {
      height: 8px;
      border-radius: 4px;
      background: var(--surface-2);
      overflow: hidden;
    }

    .bar-fill {
      height: 100%;
      border-radius: 4px;
      transform-origin: left center;
    }

    .bar-emerald { background: var(--emerald); width: 12%; }
    .bar-amber { background: var(--amber); width: 26%; }
    .bar-coral { background: var(--coral); width: 42%; }

    @keyframes barGrow {
      from { transform: scaleX(0); }
      to { transform: scaleX(1); }
    }

    @media (prefers-reduced-motion: no-preference) {
      .bar-fill { animation: barGrow 700ms cubic-bezier(0.22, 1, 0.36, 1) both; }
      .bar-amber { animation-delay: 120ms; }
      .bar-coral { animation-delay: 240ms; }
    }

    .bench-foot {
      margin-top: auto;
      display: flex;
      gap: 16px;
      flex-wrap: wrap;
      font-family: var(--font-mono);
      font-size: 11px;
      color: var(--muted);
    }

    /* Compact Improvements List */
    .imp-list {
      margin: 0;
      padding: 0;
      list-style: none;
      display: flex;
      flex-direction: column;
      gap: 12px;
      font-size: 14px;
      color: var(--muted);
    }

    .imp-list li {
      display: flex;
      align-items: baseline;
      gap: 10px;
    }

    .imp-list li::before {
      content: "";
      width: 7px;
      height: 7px;
      border-radius: 2px;
      background: var(--amber);
      flex-shrink: 0;
      transform: translateY(-1px);
    }

    .imp-list li:first-child::before { background: var(--emerald); }
    .imp-list li:last-child::before { background: var(--coral); }

    .imp-link {
      margin-top: auto;
      font-size: 13px;
      color: var(--ink);
      text-decoration: none;
      border-bottom: 1px solid var(--border-hi);
      width: fit-content;
    }

    .imp-link:hover { border-color: var(--emerald); color: var(--emerald); }

    footer {
      border-top: 1px solid var(--border);
      padding-top: 20px;
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 16px;
      flex-wrap: wrap;
      font-size: 13px;
      color: var(--muted);
    }

    .foot-links {
      display: flex;
      gap: 16px;
      flex-wrap: wrap;
    }

    .foot-links a {
      text-decoration: none;
    }

    .foot-links a:hover { color: var(--ink); }

    @media (max-width: 860px) {
      .hero, .lower-grid { grid-template-columns: 1fr; gap: 24px; }
    }

    @media (max-width: 520px) {
      .topbar { padding: 16px; }
      .wrap { padding: 16px 16px 40px; gap: 28px; }
    }
  </style>
</head>
<body>
  <div class="accent-bar" aria-hidden="true"></div>

  <header class="topbar">
    <a class="brand" href="/">
      <svg width="32" height="32" viewBox="0 0 512 512" fill="none" aria-hidden="true">
        <rect x="24" y="24" width="464" height="464" rx="112" fill="#13181D" />
        <rect x="25.5" y="25.5" width="461" height="461" rx="110.5" stroke="#242E38" stroke-width="3" />
        <circle cx="222" cy="256" r="104" stroke="#F3F6F8" stroke-width="28" />
        <circle cx="222" cy="256" r="34" fill="#10B981" />
        <circle cx="211" cy="245" r="8" fill="#A7F3D0" />
        <path d="M 358 192 A 92 92 0 0 1 358 320" stroke="#10B981" stroke-width="24" stroke-linecap="round" />
        <path d="M 398 156 A 144 144 0 0 1 398 356" stroke="#10B981" stroke-opacity="0.45" stroke-width="22" stroke-linecap="round" />
      </svg>
      <span>CamSpeak</span>
    </a>
    <div class="top-right">
      <a href="${GITHUB_REPO_URL}" rel="noopener">GitHub</a>
      <span class="ver-pill">v${ver}</span>
    </div>
  </header>

  <main class="wrap">
    <section class="hero">
      <div>
        <h1>Your phone.<br><span class="hl">Windows 11 webcam.</span></h1>
        <p class="hero-sub">
          Encrypted USB and Wi-Fi camera plus 48 kHz microphone. Built in Rust, free, and open source.
        </p>

        <div class="cta-row">
          <a class="btn btn-primary" id="cta-win" href="/download/windows">
            <span>Windows 11</span>
            <span class="btn-size">${winSize}</span>
          </a>
          <a class="btn" id="cta-and" href="/download/android">
            <span>Android APK</span>
            <span class="btn-size">${apkSize}</span>
          </a>
        </div>

        <details class="sha-mini">
          <summary>SHA-256 checksums</summary>
          <div class="sha-grid">
            <div class="sha-row">
              <span class="sha-val" title="${winSha}">WIN · ${winName} · ${winSha}</span>
              <button type="button" class="copy-btn" data-hash="${winSha}">Copy</button>
            </div>
            <div class="sha-row">
              <span class="sha-val" title="${apkSha}">APK · ${apkName} · ${apkSha}</span>
              <button type="button" class="copy-btn" data-hash="${apkSha}">Copy</button>
            </div>
          </div>
        </details>
      </div>

      <!-- Animated Warm-Palette Hardware Signal Graphic -->
      <div class="motion-stage" id="motion-stage" data-paused="false">
        <div class="stage-top">
          <span class="stage-status"><span class="live-dot"></span><span id="link-text">USB · 1 ms · E2EE</span></span>
          <div class="stage-controls">
            <div class="seg-group" role="group" aria-label="Transport preview">
              <button type="button" class="seg-btn" id="m-usb" aria-pressed="true">USB</button>
              <button type="button" class="seg-btn" id="m-wifi" aria-pressed="false">Wi-Fi</button>
            </div>
            <div class="seg-group" role="group" aria-label="Aspect preview">
              <button type="button" class="seg-btn" id="m-169" aria-pressed="true">16:9</button>
              <button type="button" class="seg-btn" id="m-916" aria-pressed="false">9:16</button>
            </div>
            <button type="button" class="motion-toggle" id="btn-pause-motion">Pause</button>
          </div>
        </div>

        <svg class="stage-svg" viewBox="0 0 520 244" fill="none" role="img" aria-label="Animated encrypted stream from Android phone to Windows 11 virtual camera">
          <defs>
            <linearGradient id="warmStream" x1="0%" y1="0%" x2="100%" y2="0%">
              <stop offset="0%" stop-color="#f97316"/>
              <stop offset="50%" stop-color="#f59e0b"/>
              <stop offset="100%" stop-color="#10b981"/>
            </linearGradient>
          </defs>

          <!-- Android Device (Left) -->
          <rect x="14" y="22" width="118" height="200" rx="18" fill="#0d0c0b" stroke="#3b352d" stroke-width="1.5"/>
          <rect x="23" y="34" width="100" height="176" rx="10" fill="#181613" stroke="#2a2620"/>
          <rect x="57" y="40" width="32" height="3" rx="1.5" fill="#3a342c"/>
          <!-- Phone live viewfinder -->
          <rect id="svg-phone-vf" x="31" y="54" width="84" height="72" rx="6" fill="#100f0d" stroke="#2f2b25"/>
          <circle class="ring-pulse" cx="73" cy="90" r="19" stroke="#f59e0b" stroke-width="1.2"/>
          <circle cx="73" cy="90" r="11" stroke="#f5f2eb" stroke-width="2"/>
          <circle cx="73" cy="90" r="4" fill="#10b981"/>
          <text x="73" y="146" text-anchor="middle" fill="#a69e90" font-family="JetBrains Mono, monospace" font-size="9.5" id="svg-phone-lbl">ANDROID · USB</text>
          <!-- Phone mini control pills -->
          <rect x="31" y="158" width="26" height="16" rx="4" fill="#23201b"/>
          <rect x="60" y="158" width="26" height="16" rx="4" fill="#142921" stroke="#10b981" stroke-width="0.8"/>
          <rect x="89" y="158" width="26" height="16" rx="4" fill="#2b2113" stroke="#f59e0b" stroke-width="0.8"/>
          <text x="73" y="196" text-anchor="middle" fill="#6f685d" font-family="JetBrains Mono, monospace" font-size="8.5">H.264 · 48kHz</text>

          <!-- Animated Encrypted Tunnel Bridge (Center) -->
          <line x1="138" y1="114" x2="236" y2="114" stroke="#2d2923" stroke-width="2" stroke-dasharray="4 4"/>
          <line x1="138" y1="114" x2="236" y2="114" stroke="url(#warmStream)" stroke-width="2" stroke-opacity="0.45"/>
          <circle class="pkt pkt-1" cx="140" cy="114" r="4.5" fill="#10b981"/>
          <circle class="pkt pkt-2" cx="140" cy="114" r="4" fill="#f59e0b"/>
          <circle class="pkt pkt-3" cx="140" cy="114" r="4" fill="#f97316"/>
          <rect x="150" y="76" width="76" height="22" rx="6" fill="#1b1916" stroke="#363029"/>
          <text x="188" y="90.5" text-anchor="middle" fill="#f59e0b" font-family="JetBrains Mono, monospace" font-size="9.5" id="svg-tunnel-lbl">1 ms USB</text>
          <text x="188" y="138" text-anchor="middle" fill="#8b8377" font-family="JetBrains Mono, monospace" font-size="8.5">X25519 AEAD</text>

          <!-- Windows 11 Virtual Camera Monitor (Right) -->
          <rect x="242" y="22" width="264" height="172" rx="10" fill="#0d0c0b" stroke="#3b352d" stroke-width="1.5"/>
          <rect x="252" y="34" width="244" height="118" rx="6" fill="#171512" stroke="#2c2822"/>
          <!-- Active framing box (switches 16:9 <-> 9:16) -->
          <rect id="svg-pc-frame" x="260" y="42" width="228" height="102" rx="5" fill="#1f1c18" stroke="#10b981" stroke-width="1.2"/>
          <circle cx="374" cy="93" r="18" stroke="#f5f2eb" stroke-width="2.2"/>
          <circle cx="374" cy="93" r="6" fill="#10b981"/>
          <circle cx="372" cy="91" r="1.5" fill="#a7f3d0"/>
          <path d="M 400 81 A 16 16 0 0 1 400 105" stroke="#10b981" stroke-width="2.2" stroke-linecap="round"/>
          <path d="M 408 74 A 24 24 0 0 1 408 112" stroke="#10b981" stroke-width="2" stroke-linecap="round" opacity="0.45"/>
          <text x="268" y="56" fill="#10b981" font-family="JetBrains Mono, monospace" font-size="9" id="svg-pc-res">1920x1080 · 16:9</text>

          <!-- Animated live audio waveform bars on PC bottom strip -->
          <rect x="252" y="160" width="244" height="24" rx="5" fill="#171512" stroke="#2c2822"/>
          <text x="262" y="175" fill="#a69e90" font-family="JetBrains Mono, monospace" font-size="9">MIC LIVE</text>
          <g transform="translate(324, 165)">
            <rect class="wave-bar w1" x="0" y="0" width="6" height="14" rx="2" fill="#10b981"/>
            <rect class="wave-bar w2" x="10" y="0" width="6" height="14" rx="2" fill="#10b981"/>
            <rect class="wave-bar w3" x="20" y="0" width="6" height="14" rx="2" fill="#10b981"/>
            <rect class="wave-bar w4" x="30" y="0" width="6" height="14" rx="2" fill="#f59e0b"/>
            <rect class="wave-bar w5" x="40" y="0" width="6" height="14" rx="2" fill="#f59e0b"/>
            <rect class="wave-bar w6" x="50" y="0" width="6" height="14" rx="2" fill="#f97316"/>
            <rect class="wave-bar w7" x="60" y="0" width="6" height="14" rx="2" fill="#10b981"/>
          </g>
          <text x="488" y="175" text-anchor="end" fill="#10b981" font-family="JetBrains Mono, monospace" font-size="9">WIN 11</text>

          <!-- Monitor stand -->
          <rect x="352" y="194" width="44" height="14" rx="2" fill="#26231e"/>
          <rect x="328" y="208" width="92" height="6" rx="3" fill="#36312a"/>
        </svg>
      </div>
    </section>

    <section class="lower-grid">
      <div class="panel">
        <div class="panel-head">
          <h2>Resource benchmark</h2>
          <span class="panel-tag">Windows 11 · Ryzen 7 5700X</span>
        </div>
        <div class="bench-list">
          <div class="bench-row">
            <div class="bench-top">
              <span class="bench-name">Idle in System Tray</span>
              <span class="bench-nums"><strong>8.7 MB</strong> RAM &middot; <strong>0.0%</strong> CPU</span>
            </div>
            <div class="bar-track"><div class="bar-fill bar-emerald"></div></div>
          </div>

          <div class="bench-row">
            <div class="bench-top">
              <span class="bench-name">Active 720p30 stream in tray</span>
              <span class="bench-nums"><strong>19.9 MB</strong> RAM &middot; <strong>1.4%</strong> CPU</span>
            </div>
            <div class="bar-track"><div class="bar-fill bar-amber"></div></div>
          </div>

          <div class="bench-row">
            <div class="bench-top">
              <span class="bench-name">Active 720p30 with preview window open</span>
              <span class="bench-nums"><strong>2.1%</strong> CPU &middot; <strong>1 ms</strong> USB / <strong>4 ms</strong> Wi-Fi</span>
            </div>
            <div class="bar-track"><div class="bar-fill bar-coral"></div></div>
          </div>
        </div>
        <div class="bench-foot">
          <span>WebView2 suspends when hidden</span>
          <span>Local network only</span>
        </div>
      </div>

      <div class="panel">
        <div class="panel-head">
          <h2>What is new</h2>
          <span class="panel-tag">v${ver}</span>
        </div>
        <ul class="imp-list">
          ${improvementItems}
        </ul>
        <a class="imp-link" href="${GITHUB_REPO_URL}/releases/tag/v${ver}" rel="noopener">Full release notes on GitHub</a>
      </div>
    </section>

    <footer>
      <span>CamSpeak v${ver} &middot; MIT License</span>
      <div class="foot-links">
        <a href="${GITHUB_REPO_URL}" rel="noopener">GitHub</a>
        <a href="/latest.json">Manifest JSON</a>
      </div>
    </footer>
  </main>

  <script>
    (() => {
      // Auto-promote Android APK button when opened on Android.
      if (/Android/i.test(navigator.userAgent)) {
        const winBtn = document.getElementById("cta-win");
        const andBtn = document.getElementById("cta-and");
        if (winBtn && andBtn) {
          winBtn.classList.remove("btn-primary");
          andBtn.classList.add("btn-primary");
          andBtn.parentElement.prepend(andBtn);
        }
      }

      const stage = document.getElementById("motion-stage");
      const linkText = document.getElementById("link-text");
      const phoneLbl = document.getElementById("svg-phone-lbl");
      const tunnelLbl = document.getElementById("svg-tunnel-lbl");
      const pcFrame = document.getElementById("svg-pc-frame");
      const pcRes = document.getElementById("svg-pc-res");
      const bUsb = document.getElementById("m-usb");
      const bWifi = document.getElementById("m-wifi");
      const b169 = document.getElementById("m-169");
      const b916 = document.getElementById("m-916");
      const pauseBtn = document.getElementById("btn-pause-motion");

      let mode = "usb";
      let aspect = "169";

      function syncStage() {
        const isUsb = mode === "usb";
        const isVert = aspect === "916";
        bUsb.setAttribute("aria-pressed", String(isUsb));
        bWifi.setAttribute("aria-pressed", String(!isUsb));
        b169.setAttribute("aria-pressed", String(!isVert));
        b916.setAttribute("aria-pressed", String(isVert));
        linkText.textContent = isUsb ? "USB · 1 ms · E2EE" : "Wi-Fi · 4 ms · E2EE";
        phoneLbl.textContent = isUsb ? "ANDROID · USB" : "ANDROID · WI-FI";
        tunnelLbl.textContent = isUsb ? "1 ms USB" : "4 ms Wi-Fi";
        if (isVert) {
          pcFrame.setAttribute("x", "336");
          pcFrame.setAttribute("width", "76");
          pcRes.textContent = "1080x1920 · 9:16";
        } else {
          pcFrame.setAttribute("x", "260");
          pcFrame.setAttribute("width", "228");
          pcRes.textContent = "1920x1080 · 16:9";
        }
      }

      bUsb?.addEventListener("click", () => { mode = "usb"; syncStage(); });
      bWifi?.addEventListener("click", () => { mode = "wifi"; syncStage(); });
      b169?.addEventListener("click", () => { aspect = "169"; syncStage(); });
      b916?.addEventListener("click", () => { aspect = "916"; syncStage(); });

      pauseBtn?.addEventListener("click", () => {
        const paused = stage.dataset.paused === "true";
        stage.dataset.paused = String(!paused);
        pauseBtn.textContent = paused ? "Pause" : "Play";
      });

      for (const btn of document.querySelectorAll("[data-hash]")) {
        btn.addEventListener("click", async () => {
          try {
            await navigator.clipboard.writeText(btn.dataset.hash);
            btn.textContent = "Copied";
            setTimeout(() => { btn.textContent = "Copy"; }, 1400);
          } catch {}
        });
      }
    })();
  </script>
</body>
</html>`;
}

export default {
  async fetch(request, env) {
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

      const manifest = await fetchUpstreamManifest(url.origin, fresh, env);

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
