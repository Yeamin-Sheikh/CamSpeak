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
    private var workerThread: Thread? = null

    fun setMuted(isMuted: Boolean) {
        muted.set(isMuted)
        if (isMuted) onLevel(0f)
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

            val recorder = createRecorder(sampleRate, channelConfig, encoding, minBuf)
            if (recorder == null || recorder.state != AudioRecord.STATE_INITIALIZED) {
                running.set(false)
                onError(
                    "CS-AUD-502",
                    "Phone microphone unavailable",
                    "Android AudioRecord could not initialize at 48 kHz mono.",
                    "Grant Microphone permission and close any voice recorder or active phone call.",
                )
                return@Thread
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

            val pcm = ByteArray(chunkBytes)
            val silence = ByteArray(chunkBytes)
            var frameIdx = 0L

            try {
                recorder.startRecording()
                while (running.get()) {
                    val read = recorder.read(pcm, 0, pcm.size)
                    if (read <= 0) {
                        Thread.sleep(5)
                        continue
                    }

                    val ptsUs = (frameIdx * 20_000L)
                    frameIdx += 1

                    if (muted.get()) {
                        onLevel(0f)
                        if (CamSpeakNative.nativeIsConnected()) {
                            CamSpeakNative.nativePushAudioFrame(silence, sampleRate, 1, ptsUs)
                        }
                        continue
                    }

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
                if (running.get()) {
                    onError(
                        "CS-AUD-502",
                        "Microphone capture interrupted",
                        e.message ?: e.javaClass.simpleName,
                        "Tap Start Streaming to resume microphone capture.",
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
        try {
            workerThread?.join(500)
        } catch (_: Exception) {
        }
        workerThread = null
    }
}
