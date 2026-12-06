// CamSpeak PC minimal dashboard controller.
// Connects over localhost WebSocket for live telemetry + binary JPEG preview frames,
// manages native <dialog> modals, Popover three-dot camera options, Cloudflare updates,
// and cursor-anchored right-click Cut/Copy/Paste/Select All menu.

(() => {
  const $ = (id) => document.getElementById(id);

  const canvas = $("preview-canvas");
  const ctx = canvas.getContext("2d");
  const standbyEl = $("monitor-standby");
  const standbyTitle = $("standby-title");
  const standbySub = $("standby-sub");
  const connChip = $("conn-chip");
  const connLabel = $("conn-label");
  const transportTag = $("transport-tag");
  const phoneLabel = $("phone-label");
  const badgePaused = $("badge-paused");

  const mRes = $("m-res");
  const mFps = $("m-fps");
  const mBitrate = $("m-bitrate");
  const mRtt = $("m-rtt");

  const btnMuteMic = $("btn-mute-mic");
  const micBtnLabel = $("mic-btn-label");
  const aecPill = $("aec-pill");
  const btnPopoutViewer = $("btn-popout-viewer");
  const gainSlider = $("gain-slider");
  const gainVal = $("gain-val");
  const vuSegmentsEl = $("vu-segments");

  const selLens = $("sel-lens");
  const selFormat = $("sel-format");
  const selOrient = $("sel-orient");
  const btnPauseCam = $("btn-pause-cam");
  const btnCamMore = $("btn-cam-more");
  const camMoreMenu = $("cam-more-menu");
  const btnRotate = $("btn-rotate");
  const rotVal = $("rot-val");
  const btnMirrorOut = $("btn-mirror-out");
  const mirrorOutVal = $("mirror-out-val");
  const btnTorch = $("btn-torch");
  const torchVal = $("torch-val");
  const btnFocus = $("btn-focus");
  const moreVer = $("more-ver");

  const usbTitle = $("usb-title");
  const usbSub = $("usb-sub");
  const btnUsbLaunch = $("btn-usb-launch");
  const lanIpInput = $("lan-ip-input");
  const pinInput = $("pin-input");
  const portLabel = $("port-label");
  const qrMiniImg = $("qr-mini-img");
  const qrLargeImg = $("qr-large-img");
  const qrIpText = $("qr-ip-text");
  const qrPinText = $("qr-pin-text");

  const vcamDot = $("vcam-dot");
  const vcamClients = $("vcam-clients");
  const vcamDetail = $("vcam-detail");
  const vmicDot = $("vmic-dot");
  const vmicLabel = $("vmic-label");
  const vmicDetail = $("vmic-detail");
  const driverCta = $("driver-cta");

  const diagBody = $("diag-body");
  const btnClearErrors = $("btn-clear-errors");
  const toastEl = $("toast");

  const settingsDialog = $("settings-dialog");
  const qrDialog = $("qr-dialog");
  const cfgHostName = $("cfg-host-name");
  const cfgAudioOut = $("cfg-audio-out");
  const cfgNoiseGate = $("cfg-noise-gate");
  const gateVal = $("gate-val");
  const cfgTheme = $("cfg-theme");
  const cfgStartWin = $("cfg-start-win");
  const cfgTrayClose = $("cfg-tray-close");
  const cfgAutoWake = $("cfg-auto-wake");
  const cfgAec = $("cfg-aec");
  const cfgMirror = $("cfg-mirror");

  const appVerLabel = $("app-ver-label");
  const updateSummary = $("update-summary");
  const btnCheckUpdates = $("btn-check-updates");
  const btnDownloadPage = $("btn-download-page");
  const btnInstallUpdate = $("btn-install-update");

  // Build 28 segmented VU bars once.
  const vuBars = [];
  for (let i = 0; i < 28; i++) {
    const seg = document.createElement("div");
    seg.className = "vu-seg";
    vuSegmentsEl.appendChild(seg);
    vuBars.push(seg);
  }

  let currentState = null;
  let activeRotation = 0;
  let activeTorch = false;
  let activeMirrorOut = false;
  let activeUsbSerial = null;
  let lastPin = "";
  let lastIp = "";
  let lastCapsKey = "";
  let lastFormatKey = "";
  let lastOutputsKey = "";
  let lastUpdateKey = "";
  let toastTimer = null;
  let previewPending = false;
  let useWebCodecs = typeof VideoDecoder === "function" && typeof EncodedVideoChunk === "function";
  let webDecoder = null;
  let webDecoderCodec = "";
  let webWaitingKey = true;
  let webLatestRot = 0;
  let webLatestMirror = false;
  let webLatestW = 0;
  let webLatestH = 0;
  let activeWs = null;

  function showToast(msg) {
    toastEl.textContent = msg;
    toastEl.hidden = false;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => {
      toastEl.hidden = true;
    }, 3000);
  }

  async function postAction(payload, silent = false) {
    try {
      const res = await fetch("/api/action", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      const data = await res.json();
      if (!silent && data.message) {
        showToast(data.message);
      }
      return data;
    } catch (e) {
      if (!silent) showToast(`Action failed: ${e.message}`);
      return { ok: false };
    }
  }

  function applyTheme(theme) {
    if (theme === "light" || theme === "dark") {
      document.documentElement.dataset.theme = theme;
    } else {
      delete document.documentElement.dataset.theme;
    }
  }

  const darkQuery = window.matchMedia("(prefers-color-scheme: dark)");
  darkQuery.addEventListener("change", () => {
    if (currentState?.config?.theme === "system") {
      applyTheme("system");
    }
  });

  function updateVuMeter(rms, peak, muted) {
    const level = muted ? 0 : Math.min(1, Math.max(rms * 2.2, peak * 0.9));
    const lit = Math.round(level * vuBars.length);
    for (let i = 0; i < vuBars.length; i++) {
      const el = vuBars[i];
      if (i < lit) {
        if (i >= 24) el.className = "vu-seg on-red";
        else if (i >= 18) el.className = "vu-seg on-amber";
        else el.className = "vu-seg on-green";
      } else {
        el.className = "vu-seg";
      }
    }
  }

  function renderTelemetry(packet) {
    currentState = packet;
    const tel = packet.telemetry;
    const cfg = packet.config;
    const outputs = packet.audio_outputs || [];
    const clients = packet.vcam_clients || 0;
    const ver = packet.app_version || "1.0.0";
    const upd = packet.update;

    appVerLabel.textContent = `v${ver}`;
    moreVer.textContent = `v${ver}`;

    applyTheme(cfg.theme);
    canvas.classList.toggle("mirrored", Boolean(cfg.mirror_preview));
    activeMirrorOut = Boolean(cfg.mirror_output);
    mirrorOutVal.textContent = activeMirrorOut ? "On" : "Off";

    connChip.dataset.state = tel.state;
    const streaming = tel.state === "streaming";
    if (streaming) {
      connLabel.textContent = tel.phone_name || "Phone streaming";
      transportTag.hidden = false;
      transportTag.textContent = tel.transport === "usb" ? "USB" : "Wi-Fi";
      phoneLabel.hidden = false;
      phoneLabel.textContent = tel.phone_model
        ? `${tel.phone_name} · ${tel.phone_model}`
        : tel.phone_name;
    } else if (tel.state === "pairing") {
      connLabel.textContent = "Handshaking...";
      transportTag.hidden = true;
      phoneLabel.hidden = true;
    } else if (tel.state === "error") {
      connLabel.textContent = "Listener error";
      transportTag.hidden = true;
      phoneLabel.hidden = true;
    } else {
      connLabel.textContent = "Waiting for phone";
      transportTag.hidden = true;
      phoneLabel.hidden = true;
    }

    badgePaused.hidden = !tel.video_paused;
    if (!streaming) {
      standbyEl.hidden = false;
      standbyTitle.textContent = "Camera on standby";
      standbySub.textContent =
        "Open CamSpeak on Android or start a meeting in Google Meet, Zoom, Discord, or OBS to auto-connect.";
    } else if (tel.video_paused) {
      standbyEl.hidden = false;
      standbyTitle.textContent = "Camera paused";
      standbySub.textContent =
        "Virtual camera is showing a neutral privacy slate. Click Resume cam to continue.";
    } else if (tel.frames_decoded > 0) {
      standbyEl.hidden = true;
    }

    mRes.textContent =
      tel.video_width > 0 ? `${tel.video_width}x${tel.video_height}` : "--";
    mFps.textContent = streaming ? tel.video_fps.toFixed(1) : "0.0";
    mBitrate.textContent = streaming ? String(tel.bitrate_kbps) : "0";
    mRtt.textContent = streaming ? String(tel.rtt_ms) : "--";

    btnMuteMic.setAttribute("aria-pressed", String(tel.audio_muted));
    btnMuteMic.classList.toggle("is-muted", Boolean(tel.audio_muted));
    micBtnLabel.textContent = tel.audio_muted ? "Mic muted" : "Mic live";
    if (aecPill) {
      const showAec = streaming && Boolean(cfg.echo_cancellation) && !tel.audio_muted;
      aecPill.hidden = !showAec;
      if (showAec) {
        const suppressing = Boolean(tel.aec_suppressing);
        aecPill.dataset.suppressing = String(suppressing);
        aecPill.textContent = tel.aec_active ? (suppressing ? "AEC · Active" : "AEC") : "AEC · Standby";
        aecPill.title = tel.aec_device
          ? `Speaker echo cancellation referencing: ${tel.aec_device}`
          : "Speaker echo cancellation (WebRTC AEC3)";
      }
    }
    if (document.activeElement !== gainSlider) {
      gainSlider.value = String(tel.audio_gain_pct);
      gainVal.textContent = `${tel.audio_gain_pct}%`;
    }
    updateVuMeter(tel.audio_rms, tel.audio_peak, tel.audio_muted);

    btnPauseCam.setAttribute("aria-pressed", String(tel.video_paused));
    btnPauseCam.textContent = tel.video_paused ? "Resume cam" : "Pause cam";

    const caps = tel.capabilities;
    if (caps) {
      activeRotation = caps.rotation_deg || 0;
      rotVal.textContent = `${activeRotation}°`;
      activeTorch = Boolean(caps.torch_on);
      torchVal.textContent = activeTorch ? "On" : "Off";

      if (
        caps.orientation_mode &&
        document.activeElement !== selOrient &&
        ["auto", "landscape", "portrait"].includes(caps.orientation_mode)
      ) {
        selOrient.value = caps.orientation_mode;
      }

      const capsKey = JSON.stringify(
        (caps.cameras || []).map((c) => [c.id, c.label, c.facing])
      );
      if (capsKey !== lastCapsKey) {
        lastCapsKey = capsKey;
        selLens.innerHTML = "";
        for (const cam of caps.cameras || []) {
          const opt = document.createElement("option");
          opt.value = cam.id;
          opt.textContent = cam.label;
          selLens.appendChild(opt);
        }
      }
      selLens.disabled = !streaming || (caps.cameras || []).length === 0;
      if (caps.active_camera_id && document.activeElement !== selLens) {
        selLens.value = caps.active_camera_id;
      }

      // Dynamically restrict Video quality options to what the active phone camera truly supports,
      // and hide Flashlight when the active lens (e.g. front selfie camera) has no LED flash.
      const activeCam =
        (caps.cameras || []).find((c) => c.id === caps.active_camera_id) ||
        (caps.cameras || [])[0];
      if (activeCam) {
        btnTorch.hidden = !activeCam.has_flash;
        const formatPairs = [];
        const resList = activeCam.resolutions || [];
        const fpsList = activeCam.fps_options && activeCam.fps_options.length ? activeCam.fps_options : [30];
        for (const r of resList) {
          for (const fps of fpsList) {
            formatPairs.push({ w: r.width, h: r.height, fps });
          }
        }
        const fmtKey = JSON.stringify(formatPairs);
        if (fmtKey !== lastFormatKey && formatPairs.length > 0) {
          lastFormatKey = fmtKey;
          selFormat.innerHTML = "";
          for (const f of formatPairs) {
            const opt = document.createElement("option");
            opt.value = `${f.w}x${f.h}x${f.fps}`;
            opt.textContent = `${Math.min(f.w, f.h)}p · ${f.fps} fps`;
            selFormat.appendChild(opt);
          }
        }
        const activeFmtVal = `${caps.active_width}x${caps.active_height}x${caps.active_fps}`;
        if (
          document.activeElement !== selFormat &&
          Array.from(selFormat.options).some((o) => o.value === activeFmtVal)
        ) {
          selFormat.value = activeFmtVal;
        }
      }
    } else {
      selLens.disabled = true;
    }

    const adbDevs = tel.adb_devices || [];
    const readyDev = adbDevs.find((d) => d.state === "device");
    const unauthDev = adbDevs.find((d) => d.state === "unauthorized");
    if (readyDev) {
      activeUsbSerial = readyDev.serial;
      usbTitle.textContent = readyDev.model || readyDev.serial;
      usbSub.textContent = readyDev.tunnel_active
        ? "USB tunnel ready (low-latency cable mode)"
        : "USB device detected, preparing tunnel...";
      btnUsbLaunch.hidden = false;
      btnUsbLaunch.textContent =
        streaming && tel.transport === "usb" ? "Relaunch USB" : "Connect USB";
    } else if (unauthDev) {
      activeUsbSerial = null;
      usbTitle.textContent = `${unauthDev.model || unauthDev.serial} (locked)`;
      usbSub.textContent = "Unlock phone and tap Allow USB debugging";
      btnUsbLaunch.hidden = true;
    } else {
      activeUsbSerial = null;
      usbTitle.textContent = "USB cable";
      usbSub.textContent = "Plug in Android with USB debugging enabled";
      btnUsbLaunch.hidden = true;
    }

    const ip = (tel.local_ips && tel.local_ips[0]) || "127.0.0.1";
    const addrStr = `${ip}:${tel.stream_port}`;
    portLabel.textContent = `:${tel.stream_port}`;
    if (document.activeElement !== lanIpInput) lanIpInput.value = addrStr;
    if (document.activeElement !== pinInput) pinInput.value = tel.pairing_pin;
    qrIpText.textContent = addrStr;
    qrPinText.textContent = tel.pairing_pin;
    if (tel.pairing_pin !== lastPin || ip !== lastIp) {
      lastPin = tel.pairing_pin;
      lastIp = ip;
      const qrUrl = `/api/qr.svg?t=${Date.now()}`;
      qrMiniImg.src = qrUrl;
      qrLargeImg.src = qrUrl;
    }

    const drv = tel.drivers;
    const camOk = Boolean(drv.vcam_registered && drv.vcam_active);
    const micOk = Boolean(drv.vmic_installed && drv.vmic_active);
    vcamDot.dataset.ok = String(camOk);
    vcamClients.textContent =
      clients > 0 ? `· ${clients} app${clients > 1 ? "s" : ""} capturing` : "";
    vcamDetail.textContent = drv.vcam_detail;

    vmicDot.dataset.ok = String(micOk);
    vmicLabel.textContent = drv.vmic_recording_name
      ? `Mic: ${drv.vmic_recording_name}`
      : "Virtual Microphone";
    vmicDetail.textContent = drv.vmic_detail;

    driverCta.hidden = drv.vcam_registered && drv.vmic_installed;

    if (!settingsDialog.open) {
      cfgHostName.value = cfg.host_name || "";
      cfgTheme.value = cfg.theme || "system";
      cfgStartWin.checked = Boolean(cfg.start_with_windows);
      cfgTrayClose.checked = Boolean(cfg.minimize_to_tray);
      cfgAutoWake.checked = Boolean(cfg.auto_wake_on_meeting);
      if (cfgAec) cfgAec.checked = cfg.echo_cancellation !== false;
      cfgMirror.checked = Boolean(cfg.mirror_preview);
      cfgNoiseGate.value = String(Math.round(cfg.noise_gate_db || 100));
      gateVal.textContent =
        cfg.noise_gate_db >= 95 ? "Off" : `-${Math.round(cfg.noise_gate_db)} dB`;
    }

    if (upd) {
      const updKey = JSON.stringify([upd.update_available, upd.latest_version, upd.current_version, upd.notes]);
      if (updKey !== lastUpdateKey) {
        lastUpdateKey = updKey;
        if (upd.update_available) {
          updateSummary.textContent = "";
          const heading = document.createElement("div");
          heading.className = "update-heading";
          heading.textContent = `v${upd.latest_version} available`;
          updateSummary.appendChild(heading);

          const rawLines = String(upd.notes || "Verified update ready.")
            .split(/\r?\n/)
            .map((l) => l.trim())
            .filter(Boolean);
          const bulletLines = rawLines.filter((l) => /^[-*•]\s+/.test(l));
          if (bulletLines.length > 0) {
            const ul = document.createElement("ul");
            ul.className = "update-notes-list";
            for (const line of rawLines) {
              const li = document.createElement("li");
              li.textContent = line.replace(/^[-*•]\s+/, "");
              ul.appendChild(li);
            }
            updateSummary.appendChild(ul);
          } else {
            const p = document.createElement("div");
            p.textContent = rawLines.join(" ");
            updateSummary.appendChild(p);
          }
          btnInstallUpdate.hidden = false;
          btnInstallUpdate.textContent = `Download and install v${upd.latest_version}`;
        } else {
          updateSummary.textContent = `Up to date on v${upd.current_version} (checked Cloudflare).`;
          btnInstallUpdate.hidden = true;
        }
      }
    }

    const outKey = JSON.stringify(outputs);
    if (outKey !== lastOutputsKey) {
      lastOutputsKey = outKey;
      cfgAudioOut.innerHTML = `<option value="">Auto (Virtual Microphone Cable)</option>`;
      for (const name of outputs) {
        const opt = document.createElement("option");
        opt.value = name;
        opt.textContent = name;
        cfgAudioOut.appendChild(opt);
      }
      cfgAudioOut.value = cfg.preferred_audio_output || "";
    }

    const errs = tel.recent_errors || [];
    btnClearErrors.hidden = errs.length === 0;
    if (errs.length === 0) {
      diagBody.innerHTML = `<p class="diag-ok">All systems nominal. Encrypted X25519 listener ready.</p>`;
    } else {
      diagBody.innerHTML = "";
      for (const err of errs) {
        const card = document.createElement("div");
        card.className = "err-item";
        card.dataset.sev = err.severity;

        const head = document.createElement("div");
        head.className = "err-head";
        const title = document.createElement("span");
        title.className = "err-title";
        title.textContent = err.title;
        const code = document.createElement("span");
        code.className = "err-code";
        code.textContent = err.code;
        head.append(title, code);

        const reason = document.createElement("p");
        reason.className = "err-reason";
        reason.textContent = err.reason;

        const fix = document.createElement("p");
        fix.className = "err-fix";
        fix.textContent = `Next step: ${err.suggestion}`;

        card.append(head, reason, fix);
        diagBody.appendChild(card);
      }
    }
  }

  function extractAvcCodecString(annexB) {
    const limit = Math.min(annexB.length - 7, 512);
    for (let i = 0; i < limit; i++) {
      if (annexB[i] === 0 && annexB[i + 1] === 0) {
        let nalStart = -1;
        if (annexB[i + 2] === 1) nalStart = i + 3;
        else if (annexB[i + 2] === 0 && annexB[i + 3] === 1) nalStart = i + 4;
        if (nalStart > 0 && nalStart + 3 < annexB.length && (annexB[nalStart] & 0x1f) === 7) {
          const p = annexB[nalStart + 1].toString(16).padStart(2, "0");
          const c = annexB[nalStart + 2].toString(16).padStart(2, "0");
          const l = annexB[nalStart + 3].toString(16).padStart(2, "0");
          return `avc1.${p}${c}${l}`;
        }
      }
    }
    return "avc1.640029";
  }

  function paintWebCodecsFrame(frame) {
    const srcW = frame.displayWidth || frame.codedWidth;
    const srcH = frame.displayHeight || frame.codedHeight;
    const rot = webLatestRot % 360;
    const swap = rot === 90 || rot === 270;
    const outW = swap ? srcH : srcW;
    const outH = swap ? srcW : srcH;

    if (canvas.width !== outW || canvas.height !== outH) {
      canvas.width = outW;
      canvas.height = outH;
    }
    ctx.save();
    ctx.translate(outW / 2, outH / 2);
    if (webLatestMirror) ctx.scale(-1, 1);
    if (rot !== 0) ctx.rotate((rot * Math.PI) / 180);
    ctx.drawImage(frame, -srcW / 2, -srcH / 2, srcW, srcH);
    ctx.restore();
    frame.close();
    standbyEl.hidden = true;
  }

  function resetWebDecoder(codecStr) {
    try { webDecoder?.close(); } catch {}
    webDecoder = null;
    webDecoderCodec = codecStr;
    webWaitingKey = true;
    try {
      webDecoder = new VideoDecoder({
        output: (vf) => paintWebCodecsFrame(vf),
        error: () => {
          // Automatically fall back to bilinear 720p JPEG if GPU WebCodecs fails.
          useWebCodecs = false;
          try { webDecoder?.close(); } catch {}
          webDecoder = null;
          try { activeWs?.close(); } catch {}
        },
      });
      webDecoder.configure({
        codec: codecStr,
        optimizeForLatency: true,
        hardwareAcceleration: "prefer-hardware",
      });
    } catch {
      useWebCodecs = false;
      webDecoder = null;
      try { activeWs?.close(); } catch {}
    }
  }

  function renderH264Buffer(buf) {
    if (buf.byteLength <= 16) return;
    const dv = new DataView(buf);
    if (dv.getUint8(0) !== 0x01) return;
    const flags = dv.getUint8(1);
    const isKey = (flags & 1) !== 0;
    webLatestMirror = (flags & 2) !== 0;
    const w = dv.getUint16(2, true);
    const h = dv.getUint16(4, true);
    webLatestRot = dv.getUint16(6, true);
    const ptsUs = Number(dv.getBigUint64(8, true));
    const nal = new Uint8Array(buf, 16);

    if (isKey) {
      const codec = extractAvcCodecString(nal);
      if (
        !webDecoder ||
        webDecoder.state !== "configured" ||
        codec !== webDecoderCodec ||
        w !== webLatestW ||
        h !== webLatestH
      ) {
        webLatestW = w;
        webLatestH = h;
        resetWebDecoder(codec);
      }
      webWaitingKey = false;
    }
    if (webWaitingKey || !webDecoder || webDecoder.state !== "configured") return;
    if (!isKey && webDecoder.decodeQueueSize > 3) return;
    try {
      webDecoder.decode(
        new EncodedVideoChunk({
          type: isKey ? "key" : "delta",
          timestamp: ptsUs,
          data: nal,
        })
      );
    } catch {
      webWaitingKey = true;
    }
  }

  function renderPreviewBlob(blob) {
    if (previewPending) return;
    previewPending = true;
    createImageBitmap(blob)
      .then((bmp) => {
        if (canvas.width !== bmp.width || canvas.height !== bmp.height) {
          canvas.width = bmp.width;
          canvas.height = bmp.height;
        }
        ctx.drawImage(bmp, 0, 0);
        bmp.close();
        standbyEl.hidden = true;
      })
      .catch(() => {})
      .finally(() => {
        previewPending = false;
      });
  }

  function connectWs() {
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    const mode = useWebCodecs ? "h264" : "jpeg";
    const ws = new WebSocket(`${proto}//${location.host}/ws?video=${mode}`);
    activeWs = ws;
    ws.binaryType = useWebCodecs ? "arraybuffer" : "blob";

    ws.onmessage = (ev) => {
      if (typeof ev.data === "string") {
        try {
          const msg = JSON.parse(ev.data);
          if (msg.type === "telemetry") renderTelemetry(msg);
        } catch {}
      } else if (useWebCodecs && ev.data instanceof ArrayBuffer) {
        renderH264Buffer(ev.data);
      } else if (ev.data instanceof Blob) {
        renderPreviewBlob(ev.data);
      }
    };
    ws.onclose = () => setTimeout(connectWs, 1200);
    ws.onerror = () => {
      try {
        ws.close();
      } catch {}
    };
  }

  // Keep aria-expanded synced on the three-dot camera menu button
  camMoreMenu.addEventListener("toggle", (ev) => {
    btnCamMore.setAttribute("aria-expanded", String(ev.newState === "open"));
  });

  // Fallback positioning for three-dot popover if CSS Anchor Positioning is unsupported
  btnCamMore.addEventListener("click", () => {
    if (!CSS.supports("anchor-name: --a")) {
      const r = btnCamMore.getBoundingClientRect();
      camMoreMenu.style.right = `${window.innerWidth - r.right}px`;
      camMoreMenu.style.bottom = `${window.innerHeight - r.top + 6}px`;
      camMoreMenu.style.left = "auto";
      camMoreMenu.style.top = "auto";
    }
  });

  if (btnPopoutViewer) {
    btnPopoutViewer.addEventListener("click", () => {
      postAction({ action: "open_viewer" }, true);
    });
  }

  btnMuteMic.addEventListener("click", () => {
    const next = btnMuteMic.getAttribute("aria-pressed") !== "true";
    postAction({ action: "set_audio_muted", muted: next });
  });

  gainSlider.addEventListener("input", () => {
    gainVal.textContent = `${gainSlider.value}%`;
  });
  gainSlider.addEventListener("change", () => {
    postAction({ action: "set_audio_gain", pct: Number(gainSlider.value) }, true);
  });

  selLens.addEventListener("change", () => {
    if (selLens.value) {
      postAction({ action: "switch_camera", camera_id: selLens.value });
    }
  });

  selFormat.addEventListener("change", () => {
    const [w, h, fps] = selFormat.value.split("x").map(Number);
    const bitrate = w >= 1920 ? (fps >= 60 ? 9000 : 6500) : fps >= 60 ? 5500 : 4000;
    postAction({
      action: "set_video_format",
      width: w,
      height: h,
      fps,
      bitrate_kbps: bitrate,
    });
  });

  selOrient.addEventListener("change", () => {
    postAction({ action: "set_orientation_mode", mode: selOrient.value });
  });

  btnPauseCam.addEventListener("click", () => {
    const next = btnPauseCam.getAttribute("aria-pressed") !== "true";
    postAction({ action: "set_video_paused", paused: next });
  });

  btnRotate.addEventListener("click", () => {
    activeRotation = (activeRotation + 90) % 360;
    rotVal.textContent = `${activeRotation}°`;
    postAction({ action: "set_rotation", degrees: activeRotation });
  });

  btnMirrorOut.addEventListener("click", () => {
    activeMirrorOut = !activeMirrorOut;
    mirrorOutVal.textContent = activeMirrorOut ? "On" : "Off";
    postAction({ action: "set_mirror_output", enabled: activeMirrorOut });
  });

  btnTorch.addEventListener("click", () => {
    activeTorch = !activeTorch;
    torchVal.textContent = activeTorch ? "On" : "Off";
    postAction({ action: "set_torch", enabled: activeTorch });
  });

  btnFocus.addEventListener("click", () => {
    postAction({ action: "trigger_autofocus" });
    camMoreMenu.hidePopover();
  });

  $("btn-more-updates").addEventListener("click", async () => {
    camMoreMenu.hidePopover();
    showToast("Checking Cloudflare for updates...");
    const res = await postAction({ action: "check_updates" }, true);
    if (res.message) {
      showToast(res.message);
    }
    // Only open Settings if a newer update is actually ready to download and install.
    if (res.ok && res.message && res.message.toLowerCase().includes("available")) {
      if (!settingsDialog.open) settingsDialog.showModal();
    }
  });

  $("btn-reconnect").addEventListener("click", () => {
    postAction({ action: "reconnect" });
  });

  btnUsbLaunch.addEventListener("click", () => {
    if (activeUsbSerial) {
      postAction({ action: "launch_usb_phone", serial: activeUsbSerial });
    }
  });

  $("btn-copy-pin").addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(pinInput.value);
      showToast("Pairing PIN copied.");
    } catch {
      pinInput.select();
      document.execCommand("copy");
      showToast("Pairing PIN copied.");
    }
  });

  $("btn-rotate-pin").addEventListener("click", () => {
    postAction({ action: "rotate_pin" });
  });

  $("btn-install-drivers").addEventListener("click", () => {
    postAction({ action: "install_drivers" });
  });

  $("btn-reset-config").addEventListener("click", () => {
    postAction({ action: "reset_config" });
  });

  $("btn-more-reset").addEventListener("click", () => {
    try { camMoreMenu.hidePopover(); } catch {}
    postAction({ action: "reset_config" });
  });

  $("btn-reinstall-drv").addEventListener("click", () => {
    postAction({ action: "install_drivers" });
  });

  $("btn-uninstall-drv").addEventListener("click", () => {
    postAction({ action: "uninstall_drivers" });
  });

  $("btn-refresh-drv").addEventListener("click", () => {
    postAction({ action: "refresh_drivers" });
  });

  btnClearErrors.addEventListener("click", () => {
    postAction({ action: "clear_errors" }, true);
  });

  async function runUpdateCheck() {
    btnCheckUpdates.disabled = true;
    updateSummary.textContent = "Checking Cloudflare for latest release...";
    const res = await postAction({ action: "check_updates" });
    if (!res.ok && res.message) {
      updateSummary.textContent = res.message;
    }
    btnCheckUpdates.disabled = false;
  }

  btnCheckUpdates.addEventListener("click", runUpdateCheck);
  btnDownloadPage.addEventListener("click", () => {
    postAction({ action: "open_download_page" });
  });
  btnInstallUpdate.addEventListener("click", async () => {
    btnInstallUpdate.disabled = true;
    btnInstallUpdate.textContent = "Downloading and verifying SHA-256...";
    await postAction({ action: "install_update" });
    btnInstallUpdate.disabled = false;
  });

  cfgHostName.addEventListener("change", () => {
    postAction({ action: "update_host_name", host_name: cfgHostName.value });
  });

  cfgAudioOut.addEventListener("change", () => {
    postAction({ action: "set_audio_output", device: cfgAudioOut.value });
  });

  cfgNoiseGate.addEventListener("input", () => {
    const v = Number(cfgNoiseGate.value);
    gateVal.textContent = v >= 95 ? "Off" : `-${v} dB`;
  });
  cfgNoiseGate.addEventListener("change", () => {
    postAction({ action: "set_noise_gate", neg_db: Number(cfgNoiseGate.value) }, true);
  });

  cfgTheme.addEventListener("change", () => {
    applyTheme(cfgTheme.value);
    postAction({ action: "set_theme", theme: cfgTheme.value }, true);
  });

  cfgStartWin.addEventListener("change", () => {
    postAction({ action: "set_start_with_windows", enabled: cfgStartWin.checked });
  });

  cfgTrayClose.addEventListener("change", () => {
    postAction({ action: "set_minimize_to_tray", enabled: cfgTrayClose.checked }, true);
  });

  cfgAutoWake.addEventListener("change", () => {
    postAction({ action: "set_auto_wake_on_meeting", enabled: cfgAutoWake.checked }, true);
  });

  if (cfgAec) {
    cfgAec.addEventListener("change", () => {
      postAction({ action: "set_echo_cancellation", enabled: cfgAec.checked });
    });
  }

  cfgMirror.addEventListener("change", () => {
    canvas.classList.toggle("mirrored", cfgMirror.checked);
    postAction({ action: "set_mirror_preview", mirrored: cfgMirror.checked }, true);
  });

  function wireDialog(dialog, openBtns, closeBtn) {
    for (const btn of openBtns) {
      btn.addEventListener("click", () => {
        if (!dialog.open) dialog.showModal();
      });
    }
    if (closeBtn) {
      closeBtn.addEventListener("click", () => dialog.close("close"));
    }
    dialog.addEventListener("close", () => {
      dialog.returnValue = "";
    });
  }

  wireDialog(settingsDialog, [$("btn-open-settings")], $("btn-close-settings"));
  wireDialog(qrDialog, [$("btn-open-qr"), $("btn-qr-thumb")], $("btn-close-qr"));

  if (!("closedBy" in HTMLDialogElement.prototype)) {
    const outside = (e, d) => {
      const r = d.getBoundingClientRect();
      return e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom;
    };
    for (const dialog of document.querySelectorAll('dialog[closedby="any"]')) {
      let downOutside = false;
      dialog.addEventListener("pointerdown", (e) => {
        downOutside = outside(e, dialog);
      });
      dialog.addEventListener("pointerup", (e) => {
        if (downOutside && outside(e, dialog)) dialog.close();
      });
    }
  }

  // Right-click Cut / Copy / Paste / Select All context menu
  const ctxMenu = $("edit-context-menu");
  const ctxAnchor = $("ctx-anchor");
  let ctxTarget = null;

  document.addEventListener("contextmenu", (e) => {
    e.preventDefault();
    ctxTarget = e.target;

    const isEditable =
      ctxTarget instanceof HTMLInputElement ||
      ctxTarget instanceof HTMLTextAreaElement;
    const isWritable = isEditable && !ctxTarget.readOnly && !ctxTarget.disabled;
    const hasSelection = isEditable
      ? ctxTarget.selectionStart !== ctxTarget.selectionEnd
      : Boolean(window.getSelection()?.toString());

    ctxMenu.querySelector('[data-cmd="cut"]').disabled = !isWritable || !hasSelection;
    ctxMenu.querySelector('[data-cmd="copy"]').disabled = !hasSelection && !isEditable;
    ctxMenu.querySelector('[data-cmd="paste"]').disabled = !isWritable;
    ctxMenu.querySelector('[data-cmd="selectAll"]').disabled = false;

    const x = e.clientX;
    const y = e.clientY;
    if (CSS.supports("anchor-name: --a")) {
      ctxAnchor.style.left = `${x}px`;
      ctxAnchor.style.top = `${y}px`;
      try {
        ctxMenu.showPopover({ source: ctxAnchor });
      } catch {
        ctxMenu.showPopover();
      }
    } else {
      ctxMenu.style.left = `${Math.min(x, window.innerWidth - 188)}px`;
      ctxMenu.style.top = `${Math.min(y, window.innerHeight - 148)}px`;
      ctxMenu.showPopover();
    }
  });

  ctxMenu.addEventListener("click", async (e) => {
    const btn = e.target.closest(".ctx-item");
    if (!btn || btn.disabled) return;
    const cmd = btn.dataset.cmd;
    ctxMenu.hidePopover();

    const isEditable =
      ctxTarget instanceof HTMLInputElement ||
      ctxTarget instanceof HTMLTextAreaElement;

    if (cmd === "selectAll") {
      if (isEditable) {
        ctxTarget.focus();
        ctxTarget.select();
      } else {
        const range = document.createRange();
        range.selectNodeContents(document.body);
        const sel = window.getSelection();
        sel.removeAllRanges();
        sel.addRange(range);
      }
    } else if (cmd === "copy") {
      const text = isEditable
        ? ctxTarget.selectionStart !== ctxTarget.selectionEnd
          ? ctxTarget.value.slice(ctxTarget.selectionStart, ctxTarget.selectionEnd)
          : ctxTarget.value
        : window.getSelection()?.toString() || "";
      if (text) {
        try {
          await navigator.clipboard.writeText(text);
          showToast("Copied to clipboard.");
        } catch {
          document.execCommand("copy");
        }
      }
    } else if (cmd === "cut" && isEditable && !ctxTarget.readOnly) {
      const start = ctxTarget.selectionStart ?? 0;
      const end = ctxTarget.selectionEnd ?? 0;
      if (end > start) {
        const cutText = ctxTarget.value.slice(start, end);
        try {
          await navigator.clipboard.writeText(cutText);
        } catch {}
        ctxTarget.value =
          ctxTarget.value.slice(0, start) + ctxTarget.value.slice(end);
        ctxTarget.setSelectionRange(start, start);
        ctxTarget.dispatchEvent(new Event("change", { bubbles: true }));
      }
    } else if (cmd === "paste" && isEditable && !ctxTarget.readOnly) {
      try {
        const text = await navigator.clipboard.readText();
        const start = ctxTarget.selectionStart ?? ctxTarget.value.length;
        const end = ctxTarget.selectionEnd ?? ctxTarget.value.length;
        ctxTarget.value =
          ctxTarget.value.slice(0, start) + text + ctxTarget.value.slice(end);
        const caret = start + text.length;
        ctxTarget.setSelectionRange(caret, caret);
        ctxTarget.dispatchEvent(new Event("change", { bubbles: true }));
      } catch {
        showToast("Clipboard paste blocked.");
      }
    }
  });

  fetch("/api/state")
    .then((r) => r.json())
    .then(renderTelemetry)
    .catch(() => {});
  connectWs();
})();
