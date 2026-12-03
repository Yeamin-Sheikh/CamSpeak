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
  const ver = escapeHtml(manifest?.version || "1.0.0");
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
  <title>CamSpeak — Encrypted Android Webcam and Microphone for Windows 11</title>
  <style>
    :root {
      --bg: #fafafa;
      --surface: #ffffff;
      --border: #e4e4e7;
      --text: #18181b;
      --muted: #52525b;
      --accent: #059669;
      --accent-hover: #047857;
      --code-bg: #f4f4f5;
    }
    @media (prefers-color-scheme: dark) {
      :root {
        --bg: #09090b;
        --surface: #121215;
        --border: #27272a;
        --text: #fafafa;
        --muted: #a1a1aa;
        --accent: #10b981;
        --accent-hover: #059669;
        --code-bg: #18181b;
      }
    }
    * { box-sizing: border-box; }
    body {
      margin: 0;
      font-family: "Plus Jakarta Sans", -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
      background: var(--bg);
      color: var(--text);
      line-height: 1.55;
      padding: 40px 20px;
    }
    .wrap { max-width: 780px; margin: 0 auto; }
    header { display: flex; align-items: center; justify-content: space-between; gap: 16px; margin-bottom: 32px; flex-wrap: wrap; }
    .brand { display: flex; align-items: center; gap: 12px; }
    .brand h1 { font-size: 22px; margin: 0; letter-spacing: -0.02em; }
    .pill {
      font-family: ui-monospace, "JetBrains Mono", monospace;
      font-size: 12px;
      padding: 4px 10px;
      border-radius: 999px;
      border: 1px solid var(--border);
      background: var(--surface);
      color: var(--muted);
    }
    .lead { font-size: 16px; color: var(--muted); margin: 0 0 28px; max-width: 620px; }
    .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(290px, 1fr)); gap: 16px; margin-bottom: 28px; }
    .card {
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 14px;
      padding: 20px;
      display: flex;
      flex-direction: column;
      gap: 12px;
    }
    .card h2 { margin: 0; font-size: 16px; letter-spacing: -0.01em; }
    .meta { font-size: 13px; color: var(--muted); }
    .btn {
      display: inline-flex;
      align-items: center;
      justify-content: center;
      padding: 11px 16px;
      border-radius: 10px;
      background: var(--accent);
      color: #ffffff;
      text-decoration: none;
      font-weight: 600;
      font-size: 14px;
    }
    .btn:hover { background: var(--accent-hover); }
    .sha {
      font-family: ui-monospace, "JetBrains Mono", monospace;
      font-size: 11px;
      color: var(--muted);
      background: var(--code-bg);
      padding: 8px 10px;
      border-radius: 8px;
      word-break: break-all;
    }
    .steps {
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 14px;
      padding: 20px;
      margin-bottom: 24px;
    }
    .steps h3 { margin: 0 0 10px; font-size: 15px; }
    .steps ol { margin: 0; padding-left: 20px; color: var(--muted); font-size: 14px; }
    .steps li { margin-bottom: 6px; }
    footer { display: flex; gap: 16px; font-size: 13px; color: var(--muted); flex-wrap: wrap; }
    footer a { color: var(--text); text-decoration: none; border-bottom: 1px solid var(--border); }
  </style>
</head>
<body>
  <main class="wrap">
    <header>
      <div class="brand">
        <svg width="36" height="36" viewBox="0 0 64 64" fill="none" aria-hidden="true">
          <rect x="4" y="4" width="56" height="56" rx="16" fill="#059669" />
          <circle cx="29" cy="32" r="11" stroke="#ffffff" stroke-width="3.6" />
          <circle cx="29" cy="32" r="4" fill="#ffffff" />
          <path d="M44 24.5C47.2 27.6 47.2 36.4 44 39.5" stroke="#ffffff" stroke-width="3.4" stroke-linecap="round" />
          <path d="M49.5 19.5C54.6 25 54.6 39 49.5 44.5" stroke="#ffffff" stroke-width="3.4" stroke-linecap="round" opacity="0.72" />
        </svg>
        <h1>CamSpeak</h1>
      </div>
      <span class="pill">Release v${ver}</span>
    </header>

    <p class="lead">
      Use your Android phone as a low-latency encrypted webcam and microphone on Windows 11.
      Built in Rust with X25519 + ChaCha20-Poly1305 encryption, automatic USB and Wi-Fi reconnect,
      and native Windows 11 virtual camera support.
    </p>

    <section class="grid">
      <div class="card">
        <h2>Windows 11 PC Installer</h2>
        <div class="meta">${winName} &middot; ${winSize}</div>
        <div class="meta">Installs CamSpeak, pure-Rust Virtual Camera, bundled VB-CABLE virtual mic, Start Menu shortcut, and System Tray auto-start.</div>
        <a class="btn" href="/download/windows">Download for Windows 11</a>
        <div class="sha">SHA-256: ${winSha}</div>
      </div>

      <div class="card">
        <h2>Android Universal APK</h2>
        <div class="meta">${apkName} &middot; ${apkSize}</div>
        <div class="meta">Supports Android 8.0+ across arm64-v8a, armeabi-v7a, and x86_64 phones. Zero cloud account required.</div>
        <a class="btn" href="/download/android">Download for Android</a>
        <div class="sha">SHA-256: ${apkSha}</div>
      </div>
    </section>

    <section class="steps">
      <h3>Quick setup</h3>
      <ol>
        <li>Run the Windows installer once. CamSpeak registers the system camera, virtual microphone, and firewall rules automatically.</li>
        <li>Install the APK on your Android phone and open CamSpeak.</li>
        <li>Connect over USB or scan the QR code once on Wi-Fi. After first pairing, opening Google Meet, Zoom, Discord, or OBS wakes your phone stream automatically.</li>
      </ol>
    </section>

    <footer>
      <a href="${GITHUB_REPO_URL}">Source code on GitHub</a>
      <a href="/latest.json">Release manifest JSON</a>
    </footer>
  </main>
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
