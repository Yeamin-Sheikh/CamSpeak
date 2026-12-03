package com.camspeak.app.capture

import android.annotation.SuppressLint
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaRecorder
import android.media.audiofx.AcousticEchoCanceler
import android.media.audiofx.NoiseSuppressor
import com.camspeak.app.nativebridge.CamSpeakNative
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.sqrt

/**
 * Low-latency 48 kHz mono 16-bit PCM microphone capturer with optional hardware AEC & NS.
 * Delivers 20 ms chunks (960 frames = 1920 bytes) straight into the Rust encrypted audio queue.
 */
class AudioCapturer(
    private val onLevel: (Float) -> Unit,
    private val onError: (code: String, title: String, reason: String, suggestion: String) -> Unit,
) {
    private val running = AtomicBoolean(false)
    private val muted = AtomicBoolean(false)
    @Suppress("PLATFORM_CLASS_MAPPED_TO_KOTLIN")
    private val wakeLockObj = Object()
    private var workerThread: Thread? = null

    fun setMuted(isMuted: Boolean) {
        muted.set(isMuted)
        if (isMuted) {
            onLevel(0f)
        } else {
            // Wake the audio worker immediately with zero sleep lag so speaking right after
            // tapping Mic: On starts capturing without cutting off the first word.
            synchronized(wakeLockObj) {
                wakeLockObj.notifyAll()
            }
        }
    }

    @SuppressLint("MissingPermission")
    fun start() {
        if (running.getAndSet(true)) return

        workerThread = Thread({
            val sampleRate = 48000
            val channelConfig = AudioFormat.CHANNEL_IN_MONO
            val encoding = AudioFormat.ENCODING_PCM_16BIT
            val chunkSamples = 960 // 20 ms @ 48 kHz
            val chunkBytes = chunkSamples * 2
            val minBuf = AudioRecord.getMinBufferSize(sampleRate, channelConfig, encoding)
                .coerceAtLeast(chunkBytes * 4)

            val pcm = ByteArray(chunkBytes)
            val silence = ByteArray(chunkBytes)
            var frameIdx = 0L

            // Outer loop acquires Android AudioRecord ONLY while unmuted and releases the
            // microphone hardware immediately on mute so the Android mic indicator turns off
            // and other apps can freely access the microphone.
            while (running.get()) {
                if (muted.get()) {
                    onLevel(0f)
                    if (CamSpeakNative.nativeIsConnected()) {
                        val ptsUs = frameIdx * 20_000L
                        frameIdx += 1
                        CamSpeakNative.nativePushAudioFrame(silence, sampleRate, 1, ptsUs)
                    }
                    synchronized(wakeLockObj) {
                        if (running.get() && muted.get()) {
                            try {
                                wakeLockObj.wait(20)
                            } catch (_: InterruptedException) {
                            }
                        }
                    }
                    continue
                }

                val recorder = createRecorder(sampleRate, channelConfig, encoding, minBuf)
                if (recorder == null || recorder.state != AudioRecord.STATE_INITIALIZED) {
                    onLevel(0f)
                    if (running.get() && !muted.get()) {
                        onError(
                            "CS-AUD-502",
                            "Phone microphone unavailable",
                            "Android AudioRecord could not initialize at 48 kHz mono.",
                            "Grant Microphone permission and close any voice recorder or active phone call.",
                        )
                    }
                    try {
                        Thread.sleep(600)
                    } catch (_: InterruptedException) {
                    }
                    continue
                }

                // Attach platform echo canceler & noise suppressor when supported by the phone's audio HAL.
                val aec = try {
                    if (AcousticEchoCanceler.isAvailable()) {
                        AcousticEchoCanceler.create(recorder.audioSessionId)?.apply { enabled = true }
                    } else null
                } catch (_: Exception) {
                    null
                }
                val ns = try {
                    if (NoiseSuppressor.isAvailable()) {
                        NoiseSuppressor.create(recorder.audioSessionId)?.apply { enabled = true }
                    } else null
                } catch (_: Exception) {
                    null
                }

                try {
                    recorder.startRecording()
                    while (running.get() && !muted.get()) {
                        val read = recorder.read(pcm, 0, pcm.size)
                        if (read <= 0) {
                            Thread.sleep(5)
                            continue
                        }

                        val ptsUs = frameIdx * 20_000L
                        frameIdx += 1

                        // Compute normalized RMS for local VU meter bar.
                        var sumSq = 0.0
                        val samples = read / 2
                        var i = 0
                        while (i + 1 < read) {
                            val lo = pcm[i].toInt() and 0xFF
                            val hi = pcm[i + 1].toInt()
                            val s = ((hi shl 8) or lo).toShort().toFloat() / 32768f
                            sumSq += (s * s).toDouble()
                            i += 2
                        }
                        val rms = if (samples > 0) sqrt(sumSq / samples).toFloat() else 0f
                        onLevel((rms * 2.6f).coerceIn(0f, 1f))

                        if (CamSpeakNative.nativeIsConnected()) {
                            val payload = if (read == pcm.size) pcm else pcm.copyOf(read)
                            CamSpeakNative.nativePushAudioFrame(payload, sampleRate, 1, ptsUs)
                        }
                    }
                } catch (e: Exception) {
                    if (running.get() && !muted.get()) {
                        onError(
                            "CS-AUD-502",
                            "Microphone capture interrupted",
                            e.message ?: e.javaClass.simpleName,
                            "Tap Mic: On or reconnect to resume microphone capture.",
                        )
                    }
                } finally {
                    try {
                        aec?.release()
                    } catch (_: Exception) {
                    }
                    try {
                        ns?.release()
                    } catch (_: Exception) {
                    }
                    try {
                        recorder.stop()
                    } catch (_: Exception) {
                    }
                    try {
                        recorder.release()
                    } catch (_: Exception) {
                    }
                    onLevel(0f)
                }
            }
        }, "CamSpeakAudio").apply {
            priority = Thread.MAX_PRIORITY
            start()
        }
    }

    @SuppressLint("MissingPermission")
    private fun createRecorder(
        sampleRate: Int,
        channelConfig: Int,
        encoding: Int,
        bufSize: Int,
    ): AudioRecord? {
        for (source in listOf(
            MediaRecorder.AudioSource.VOICE_COMMUNICATION,
            MediaRecorder.AudioSource.MIC,
        )) {
            try {
                val ar = AudioRecord(source, sampleRate, channelConfig, encoding, bufSize)
                if (ar.state == AudioRecord.STATE_INITIALIZED) return ar
                ar.release()
            } catch (_: Exception) {
            }
        }
        return null
    }

    fun stop() {
        running.set(false)
        synchronized(wakeLockObj) {
            wakeLockObj.notifyAll()
        }
        try {
            workerThread?.join(500)
        } catch (_: Exception) {
        }
        workerThread = null
    }
}
