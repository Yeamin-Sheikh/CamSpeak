<div align="center">
  <img src="assets/logo/camspeak-logo.svg" alt="CamSpeak logo" width="220" />
  <p><strong>Encrypted Android webcam and microphone bridge for Windows 11, written in Rust.</strong></p>
  <p>
    <a href="https://camspeak.sheikhtech.workers.dev/download/windows">Download Windows 11 Installer</a>
    &middot;
    <a href="https://camspeak.sheikhtech.workers.dev/download/android">Download Android APK</a>
    &middot;
    <a href="https://camspeak.sheikhtech.workers.dev">Release Portal</a>
  </p>
</div>

CamSpeak turns any Android 8.0 or newer phone into a low-latency system webcam and system microphone on Windows 11. The wire protocol, end-to-end encryption, Windows 11 Media Foundation virtual camera COM server, desktop host, and Android native transport library are written in Rust.

## Download and install

Send the two links below to anyone running Windows 11 and Android. No extra drivers, manual setup scripts, or cloud accounts are needed.

| Platform | Package | Details | Download |
| :--- | :--- | :--- | :--- |
| Windows 11 x64 | `CamSpeak-Setup-1.2.1.exe` | Installs CamSpeak, stops any background instance cleanly, registers the 1080p default bilinear virtual camera, installs WHQL-signed VB-CABLE virtual mic, adds continuous silent-keepalive WASAPI Loopback with automatic active-speaker tracking and 900 ms external phone WebRTC AEC3 tuning plus post-AEC linear DSP, decodes full 1080p preview on the GPU via WebCodecs with a Pop-out `CamSpeak Screen` window, renders formatted bullet release notes, and suspends WebView2 in System Tray for ~11 MB idle RAM. | [Download Windows Installer](https://camspeak.sheikhtech.workers.dev/download/windows) |
| Android 8.0+ | `CamSpeak-Android-1.2.1.apk` | Universal signed APK supporting `arm64-v8a`, `armeabi-v7a`, and `x86_64` Android 8-16 phones with 1080p High Profile 1:1 VirtualDisplay screen sharing, HD 720p/1080p corner Facecam with non-overlapping portrait side placement, low-latency 10 ms clean linear voice capture paired with PC WebRTC AEC3, multi-pass Camera2 probing, 5-tier H.264 encoder fallback, Android 14-16 safe Foreground Service masks, updated Kotlin/AGP/Compose/AndroidX dependencies, and hardware release on Off. | [Download Android APK](https://camspeak.sheikhtech.workers.dev/download/android) |

Both apps verify updates over HTTPS against `https://camspeak.sheikhtech.workers.dev/latest.json` and check SHA-256 digests before launching any update.

## Seamless meeting auto-connect

After pairing once over USB or Wi-Fi, daily use takes no manual steps.

1. Leave CamSpeak running quietly in the Windows System Tray. The installer enables Start with Windows by default.
2. Open Google Meet, Zoom, Discord, Microsoft Teams, or OBS and pick **CamSpeak Camera** as your video device and **CABLE Output** as your microphone.
3. CamSpeak detects that a meeting app opened the virtual camera, broadcasts a LAN wake beacon, and triggers the USB tunnel automatically if a cable is attached.
4. Open CamSpeak on your Android phone. The app probes USB first, falls back to your saved PC address over Wi-Fi, then discovers your PC over LAN automatically and connects without tapping Start.

If a Wi-Fi network changes or a cable is unplugged mid-call, click **Reconnect** on either PC or Android to terminate the old socket cleanly and establish a fresh encrypted session.

## Features and controls

- Real Windows 11 virtual camera registered directly in Windows FrameServer with hardware H.264 decoding and zero green-bar artifacts.
- Android 1080p High Profile Screen Share with optional GPU-composited HD Facecam (`GlPipCompositor` + `ScreenShareEncoder`) using 1:1 VirtualDisplay scaling, non-overlapping side placement during portrait screen sharing, corner PiP in landscape, and a Pop-out `CamSpeak Screen` GPU viewer window on Windows for crisp native window sharing in Meet, Zoom, and Discord.
- Dedicated virtual microphone pipeline running at 48 kHz mono PCM with 10 ms framing, continuous silent-keepalive WASAPI speaker loopback, automatic active-speaker endpoint tracking, 900 ms external phone WebRTC AEC3 with clock-drift compensation and anti-howling suppression (`audio_aec.rs`), WebRTC noise suppression, high-pass filter, post-AEC linear gain and soft clipping limiter, and an 80 ms adaptive jitter buffer.
- Dual transport over USB ADB reverse tunnel at roughly 1 to 2 ms latency or Wi-Fi LAN at roughly 5 ms latency.
- Orientation control on both PC and Android supporting Auto physical sensor rotation, Horizontal 16:9, Vertical 9:16, manual 90 degree step rotation, and horizontal output mirroring.
- Minimal primary controls on screen with Switch cam, Pause camera, Mute mic, and Reconnect, while secondary actions including Torch, Rotate 90, Mirror output, Autofocus, Reset defaults, and Check for updates stay tucked behind the sticky three-dot overflow menu. PC Settings includes both Check for updates and Go to download page buttons for quick access to the Android APK from desktop.
- Native Windows 11 System Tray residency with lazy WebView2 suspension that drops Chromium UI processes completely when minimized or closed to the tray, dynamic status icon colors for idle, connecting, connected, paused, and error states, plain-English hover tooltips with device name or error details, and a right-click menu with Open, Reconnect, Pause camera, Mute microphone, Check for updates, and Exit.
- Bundled offline typography using Plus Jakarta Sans and JetBrains Mono in both light and dark themes.

## Security model

CamSpeak never relays video or audio through external servers. Every packet stays inside your USB cable or local Wi-Fi network.

- Ephemeral X25519 Diffie-Hellman key exchange generates fresh session keys on every connection.
- HKDF-SHA256 derives independent client-to-server and server-to-client keys bound to the 6-digit pairing PIN via mutual HMAC-SHA256 authentication.
- ChaCha20-Poly1305 AEAD encrypts every video, audio, and control packet with the full 24-byte wire header bound as associated data.
- Strict monotonic 64-bit sequence nonces drop replayed or altered packets immediately with `CS-SEC-202` or `CS-SEC-203`.
- Five consecutive wrong PIN attempts trigger a 15 second per-IP lockout with `CS-SEC-204`.
- Pausing the camera or losing connection replaces the webcam stream immediately with a neutral CamSpeak privacy slate rather than freezing the last frame.
- Every Windows COM export and Android JNI boundary is wrapped in `std::panic::catch_unwind` to prevent host crashes.
- In-app updates enforce HTTPS-only URLs, cap download size, verify full SHA-256 hashes while streaming to disk, and delete tampered files immediately with `CS-UPD-902`.

## Repository layout

```text
CamSpeak/
├── assets/
│   ├── fonts/                   Offline Plus Jakarta Sans and JetBrains Mono fonts
│   └── logo/                    Geometric lens and acoustic wave SVG, PNG, and multi-size ICO
├── cloudflare/
│   ├── worker.js                Cloudflare Worker serving /latest.json, download proxy, and portal
│   └── wrangler.jsonc           Worker deployment config with observability and tracing
├── crates/
│   ├── camspeak-core/           Wire protocol v1, X25519 + ChaCha20-Poly1305, H.264 parser, jitter buffer, errors
│   ├── camspeak-vcam/           Pure-Rust Windows 11 Media Foundation virtual camera COM DLL
│   ├── camspeak-pc/             Windows desktop WebView2 app, System Tray, WASAPI mic, ADB manager, updater
│   └── camspeak-android-jni/    Native Rust JNI library compiled for arm64-v8a, armeabi-v7a, x86_64
├── android/                     Kotlin and Jetpack Compose Android client with Camera2, multi-tier H.264 VideoCodecHelper, EGL PiP compositor, ZXing QR
├── installer/
│   └── CamSpeak.iss             Inno Setup 6 Windows 11 installer script
└── scripts/
    └── build-and-package.ps1    End-to-end build, multi-ABI compile, installer packaging, and checksum generator
```

## Command-line options on Windows

```powershell
camspeak.exe                    # Launch desktop UI and System Tray
camspeak.exe --minimized        # Start silently in the System Tray
camspeak.exe --headless         # Run CLI streaming daemon without a GUI window
camspeak.exe --status           # Print drivers, LAN IPs, PIN, and ADB state as JSON
camspeak.exe --check-updates    # Query Cloudflare release manifest and print JSON
camspeak.exe --setup            # Install drivers and firewall rules with UAC
camspeak.exe --uninstall-drivers
camspeak.exe --port 47820       # Override default encrypted TCP stream port
```

## Building from source

Install these tools on Windows 11 x64:

- Rust toolchain with targets `x86_64-pc-windows-msvc`, `aarch64-linux-android`, `armv7-linux-androideabi`, and `x86_64-linux-android`
- Visual Studio Build Tools with C++ desktop workload
- JDK 17, Android SDK API 36, and Android NDK 27.2
- Inno Setup 6 for compiling the Windows installer

Place the WHQL-signed VB-Audio Virtual Cable files in `drivers/vbcable/` and Android `adb.exe`, `AdbWinApi.dll`, and `AdbWinUsbApi.dll` in `drivers/adb/` before packaging the installer. Third-party binaries and Android signing keystores are intentionally excluded from this repository.

Run the full build and package script:

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\build-and-package.ps1 -Version 1.0.0
```

Outputs are written to `dist/CamSpeak-Setup-1.0.0.exe`, `dist/CamSpeak-Android-1.0.0.apk`, and `dist/checksums.json`.

## Diagnostic error codes

| Code | Meaning | Resolution |
| :--- | :--- | :--- |
| `CS-NET-101` | Port bind rejected by OS | Close duplicate CamSpeak process or pick another port in Settings |
| `CS-NET-102` | Cannot reach PC host | Confirm same Wi-Fi network, PC running, and Private firewall rule |
| `CS-NET-104` | Heartbeat watchdog timeout | Disable Android battery restrictions for CamSpeak or switch to USB |
| `CS-SEC-201` | Pairing PIN rejected | Re-enter the 6-digit PIN shown on PC or scan the QR code again |
| `CS-SEC-202` | AEAD authentication tag failed | Session closed automatically; click Reconnect for fresh keys |
| `CS-SEC-203` | Out-of-order replay rejected | Session closed automatically; reconnect on a clean network link |
| `CS-SEC-204` | PIN brute-force lockout | Wait 15 seconds and verify the 6-digit PIN on the PC screen |
| `CS-CAM-401` | H.264 encode or decode error | Automatic keyframe requested; drop to 720p 30 fps if persistent |
| `CS-CAM-402` | Android Camera2 unavailable | Grant Camera permission and close other apps using the camera |
| `CS-AUD-501` | Virtual mic cable missing | Run Install virtual drivers in Settings or re-run the Windows installer |
| `CS-DRV-601` | Virtual camera unregistered | Run Install virtual drivers in Settings or re-run the Windows installer |
| `CS-DRV-603` | Unsupported Windows build | Upgrade to Windows 11 build 22000 or newer for FrameServer support |
| `CS-ADB-702` | USB debugging unauthorized | Unlock the Android phone and accept the RSA debugging prompt |
| `CS-UPD-901` | Update server unreachable | Check internet connectivity and retry Check for updates |
| `CS-UPD-902` | Update SHA-256 mismatch | Downloaded file was deleted automatically; retry download later |

## License

MIT License. See [LICENSE](LICENSE).
