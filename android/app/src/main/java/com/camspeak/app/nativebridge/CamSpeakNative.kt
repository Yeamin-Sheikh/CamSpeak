package com.camspeak.app.nativebridge

/**
 * JNI bridge into the Rust `camspeak-android-jni` core (`libcamspeak_jni.so`).
 * Every native entry point is panic-guarded with `catch_unwind` on the Rust side.
 */
object CamSpeakNative {
    init {
        System.loadLibrary("camspeak_jni")
        nativeInit()
    }

    external fun nativeInit()

    external fun nativeConnect(
        host: String,
        port: Int,
        pin: String,
        transport: String,
        deviceName: String,
        model: String,
        capsJson: String,
    )

    external fun nativeDisconnect(reason: String)
    external fun nativeIsConnected(): Boolean

    external fun nativePushVideoConfig(
        width: Int,
        height: Int,
        fps: Int,
        rotationDeg: Int,
        spsPps: ByteArray,
    )

    external fun nativePushVideoFrame(
        annexB: ByteArray,
        ptsUs: Long,
        isKeyframe: Boolean,
    )

    external fun nativePushAudioFrame(
        pcm16Le: ByteArray,
        sampleRate: Int,
        channels: Int,
        ptsUs: Long,
    )

    external fun nativeSendCapabilities(capsJson: String)
    external fun nativeSendControlAck(ok: Boolean, message: String, capsJson: String)
    external fun nativePollEvent(): String?
    external fun nativeDiscoverLanPc(timeoutMs: Int): String
    external fun nativeProbeTcp(host: String, port: Int, timeoutMs: Int): Boolean
}
