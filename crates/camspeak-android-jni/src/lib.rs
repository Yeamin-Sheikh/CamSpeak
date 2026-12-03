//! Safe panic-guarded JNI bindings exposing the Rust CamSpeak core (`libcamspeak_jni.so`)
//! to the Kotlin Android app (`com.camspeak.app.nativebridge.CamSpeakNative`).

mod discovery;
mod session;

use jni::JNIEnv;
use jni::objects::{JByteArray, JClass, JString};
use jni::sys::{jboolean, jint, jlong, jstring};
use session::AndroidSessionManager;
use std::panic::catch_unwind;
use std::sync::OnceLock;

static MANAGER: OnceLock<AndroidSessionManager> = OnceLock::new();

fn mgr() -> &'static AndroidSessionManager {
    MANAGER.get_or_init(AndroidSessionManager::new)
}

fn get_string(env: &mut JNIEnv, s: &JString) -> String {
    env.get_string(s)
        .map(|js| js.into())
        .unwrap_or_default()
}

fn to_jstring(env: &JNIEnv, s: &str) -> jstring {
    env.new_string(s)
        .map(|js| js.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "system" fn Java_com_camspeak_app_nativebridge_CamSpeakNative_nativeInit(
    _env: JNIEnv,
    _class: JClass,
) {
    let _ = catch_unwind(|| {
        #[cfg(target_os = "android")]
        {
            android_logger::init_once(
                android_logger::Config::default()
                    .with_max_level(log::LevelFilter::Info)
                    .with_tag("CamSpeakRust"),
            );
        }
        let _ = mgr();
    });
}

#[no_mangle]
pub extern "system" fn Java_com_camspeak_app_nativebridge_CamSpeakNative_nativeConnect(
    mut env: JNIEnv,
    _class: JClass,
    host: JString,
    port: jint,
    pin: JString,
    transport: JString,
    device_name: JString,
    model: JString,
    caps_json: JString,
) {
    let _ = catch_unwind(std::panic::AssertUnwindSafe(|| {
        let host_s = get_string(&mut env, &host);
        let pin_s = get_string(&mut env, &pin);
        let transport_s = get_string(&mut env, &transport);
        let name_s = get_string(&mut env, &device_name);
        let model_s = get_string(&mut env, &model);
        let caps_s = get_string(&mut env, &caps_json);
        let port_u16 = (port.clamp(1024, 65535)) as u16;

        mgr().start_connect(host_s, port_u16, pin_s, transport_s, name_s, model_s, caps_s);
    }));
}

#[no_mangle]
pub extern "system" fn Java_com_camspeak_app_nativebridge_CamSpeakNative_nativeDisconnect(
    mut env: JNIEnv,
    _class: JClass,
    reason: JString,
) {
    let _ = catch_unwind(std::panic::AssertUnwindSafe(|| {
        let reason_s = get_string(&mut env, &reason);
        mgr().disconnect(&reason_s);
    }));
}

#[no_mangle]
pub extern "system" fn Java_com_camspeak_app_nativebridge_CamSpeakNative_nativeIsConnected(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    catch_unwind(|| u8::from(mgr().is_connected())).unwrap_or(0)
}

#[no_mangle]
pub extern "system" fn Java_com_camspeak_app_nativebridge_CamSpeakNative_nativePushVideoConfig(
    env: JNIEnv,
    _class: JClass,
    width: jint,
    height: jint,
    fps: jint,
    rotation_deg: jint,
    sps_pps: JByteArray,
) {
    let _ = catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Ok(bytes) = env.convert_byte_array(&sps_pps) {
            mgr().push_video_config(
                width.max(160) as u32,
                height.max(120) as u32,
                fps.clamp(15, 60) as u16,
                (rotation_deg.rem_euclid(360)) as u16,
                &bytes,
            );
        }
    }));
}

#[no_mangle]
pub extern "system" fn Java_com_camspeak_app_nativebridge_CamSpeakNative_nativePushVideoFrame(
    env: JNIEnv,
    _class: JClass,
    annex_b: JByteArray,
    pts_us: jlong,
    is_keyframe: jboolean,
) {
    let _ = catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Ok(bytes) = env.convert_byte_array(&annex_b) {
            mgr().push_video_frame(&bytes, pts_us.max(0) as u64, is_keyframe != 0);
        }
    }));
}

#[no_mangle]
pub extern "system" fn Java_com_camspeak_app_nativebridge_CamSpeakNative_nativePushAudioFrame(
    env: JNIEnv,
    _class: JClass,
    pcm16_le: JByteArray,
    sample_rate: jint,
    channels: jint,
    pts_us: jlong,
) {
    let _ = catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Ok(bytes) = env.convert_byte_array(&pcm16_le) {
            mgr().push_audio_frame(
                &bytes,
                sample_rate.clamp(8000, 192000) as u32,
                channels.clamp(1, 2) as u8,
                pts_us.max(0) as u64,
            );
        }
    }));
}

#[no_mangle]
pub extern "system" fn Java_com_camspeak_app_nativebridge_CamSpeakNative_nativeSendCapabilities(
    mut env: JNIEnv,
    _class: JClass,
    caps_json: JString,
) {
    let _ = catch_unwind(std::panic::AssertUnwindSafe(|| {
        let s = get_string(&mut env, &caps_json);
        mgr().send_capabilities(&s);
    }));
}

#[no_mangle]
pub extern "system" fn Java_com_camspeak_app_nativebridge_CamSpeakNative_nativeSendControlAck(
    mut env: JNIEnv,
    _class: JClass,
    ok: jboolean,
    message: JString,
    caps_json: JString,
) {
    let _ = catch_unwind(std::panic::AssertUnwindSafe(|| {
        let msg = get_string(&mut env, &message);
        let caps = get_string(&mut env, &caps_json);
        let opt = if caps.is_empty() { None } else { Some(caps.as_str()) };
        mgr().send_control_ack(ok != 0, &msg, opt);
    }));
}

#[no_mangle]
pub extern "system" fn Java_com_camspeak_app_nativebridge_CamSpeakNative_nativePollEvent(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        match mgr().poll_event_json() {
            Some(json) => to_jstring(&env, &json),
            None => std::ptr::null_mut(),
        }
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "system" fn Java_com_camspeak_app_nativebridge_CamSpeakNative_nativeDiscoverLanPc(
    env: JNIEnv,
    _class: JClass,
    timeout_ms: jint,
) -> jstring {
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let hosts = discovery::discover_lan_hosts(timeout_ms.max(250) as u64);
        let json = serde_json::to_string(&hosts).unwrap_or_else(|_| "[]".to_string());
        to_jstring(&env, &json)
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// Fast TCP reachability probe used by Android Auto-Connect to detect USB ADB tunnels
/// (`127.0.0.1`) or known LAN PCs in under 250 ms without blocking the UI thread.
#[no_mangle]
pub extern "system" fn Java_com_camspeak_app_nativebridge_CamSpeakNative_nativeProbeTcp(
    mut env: JNIEnv,
    _class: JClass,
    host: JString,
    port: jint,
    timeout_ms: jint,
) -> jboolean {
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        use std::net::{TcpStream, ToSocketAddrs};
        use std::time::Duration;
        let host_s = get_string(&mut env, &host);
        let target = format!("{host_s}:{}", port.clamp(1024, 65535));
        let Some(addr) = target.to_socket_addrs().ok().and_then(|mut it| it.next()) else {
            return 0u8;
        };
        let dur = Duration::from_millis(timeout_ms.clamp(80, 2000) as u64);
        u8::from(TcpStream::connect_timeout(&addr, dur).is_ok())
    }))
    .unwrap_or(0)
}
