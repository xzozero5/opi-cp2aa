package com.opicp2aa.companion

import android.Manifest
import android.annotation.SuppressLint
import android.content.Context
import android.content.pm.PackageManager
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.projection.MediaProjection
import android.os.Handler
import android.os.Looper
import android.view.Surface
import androidx.core.content.ContextCompat
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Mode 2: Phone Screen Mirror + `AudioPlaybackCapture` (`48 kHz` stereo `s16le` PCM) ->
 * hardware H.264 Baseline (`KEY_MAX_B_FRAMES = 0`) -> `:5290`.
 */
class MirrorCastPipeline(
    context: Context,
    private val onVideoFrame: (flags: Int, ptsUs: Long, annexB: ByteArray) -> Unit,
    private val onAudioPcm: (ptsUs: Long, pcmS16Le48kStereo: ByteArray) -> Unit,
    private val onStateChanged: (CastMeta) -> Unit,
    private val onError: (String) -> Unit,
    private val onProjectionStopped: () -> Unit
) {
    private val appContext = context.applicationContext
    private val mainHandler = Handler(Looper.getMainLooper())

    private var projection: MediaProjection? = null
    private var virtualDisplay: VirtualDisplay? = null
    private var encoder: H264SurfaceEncoder? = null
    private var encoderSurface: Surface? = null

    private val audioRunning = AtomicBoolean(false)
    private var audioThread: Thread? = null
    private var audioRecord: AudioRecord? = null

    private var currentWidth = 800
    private var currentHeight = 480
    private var currentFps = 30

    private val projectionCallback = object : MediaProjection.Callback() {
        override fun onStop() {
            stop()
            onProjectionStopped()
        }
    }

    private val stateTicker = object : Runnable {
        override fun run() {
            if (projection != null) {
                emitState()
                mainHandler.postDelayed(this, 2000L)
            }
        }
    }

    fun start(
        mediaProjection: MediaProjection,
        width: Int = 800,
        height: Int = 480,
        fps: Int = 30
    ) {
        stop()
        currentWidth = width
        currentHeight = height
        currentFps = fps
        projection = mediaProjection

        try {
            // Mandatory on Android 14+ before createVirtualDisplay
            mediaProjection.registerCallback(projectionCallback, mainHandler)

            val enc = H264SurfaceEncoder(
                width = width,
                height = height,
                fps = fps,
                onEncodedFrame = onVideoFrame
            )
            val surf = enc.start()
            encoder = enc
            encoderSurface = surf

            val densityDpi = appContext.resources.displayMetrics.densityDpi.coerceAtLeast(160)
            virtualDisplay = mediaProjection.createVirtualDisplay(
                "cp2aa-mirror",
                width,
                height,
                densityDpi,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                surf,
                null,
                mainHandler
            )

            startAudioCapture(mediaProjection)
            emitState()
            mainHandler.postDelayed(stateTicker, 2000L)
        } catch (e: Exception) {
            stop()
            onError("Mirror pipeline failed: ${e.message ?: "unknown"}")
        }
    }

    fun requestKeyframe() {
        encoder?.requestKeyframe()
    }

    fun stop() {
        mainHandler.removeCallbacks(stateTicker)
        stopAudioCapture()

        try {
            virtualDisplay?.release()
        } catch (_: Exception) {
        }
        virtualDisplay = null

        encoder?.stop()
        encoder = null

        try {
            encoderSurface?.release()
        } catch (_: Exception) {
        }
        encoderSurface = null

        val proj = projection
        projection = null
        if (proj != null) {
            try {
                proj.unregisterCallback(projectionCallback)
            } catch (_: Exception) {
            }
            try {
                proj.stop()
            } catch (_: Exception) {
            }
        }
    }

    @SuppressLint("MissingPermission")
    private fun startAudioCapture(mediaProjection: MediaProjection) {
        val hasAudioPerm = ContextCompat.checkSelfPermission(
            appContext,
            Manifest.permission.RECORD_AUDIO
        ) == PackageManager.PERMISSION_GRANTED
        if (!hasAudioPerm) return

        try {
            val captureConfig = AudioPlaybackCaptureConfiguration.Builder(mediaProjection)
                .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                .addMatchingUsage(AudioAttributes.USAGE_GAME)
                .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                .build()

            val format = AudioFormat.Builder()
                .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                .setSampleRate(48_000)
                .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
                .build()

            val minBuf = AudioRecord.getMinBufferSize(
                48_000,
                AudioFormat.CHANNEL_IN_STEREO,
                AudioFormat.ENCODING_PCM_16BIT
            ).coerceAtLeast(3840)

            val recorder = AudioRecord.Builder()
                .setAudioFormat(format)
                .setBufferSizeInBytes(minBuf * 2)
                .setAudioPlaybackCaptureConfig(captureConfig)
                .build()

            if (recorder.state != AudioRecord.STATE_INITIALIZED) {
                recorder.release()
                return
            }

            audioRecord = recorder
            audioRunning.set(true)
            recorder.startRecording()

            val thread = Thread({
                val chunk = ByteArray(3840) // 20 ms @ 48 kHz stereo s16le
                var emittedFrames = 0L
                while (audioRunning.get()) {
                    val read = recorder.read(chunk, 0, chunk.size)
                    if (read > 0) {
                        val payload = if (read == chunk.size) chunk.copyOf() else chunk.copyOf(read)
                        val ptsUs = (emittedFrames * 1_000_000L) / 48_000L
                        emittedFrames += (read / 4).toLong()
                        onAudioPcm(ptsUs, payload)
                    } else if (read < 0) {
                        break
                    }
                }
            }, "cp2aa-audio-playback-capture")
            thread.isDaemon = true
            thread.start()
            audioThread = thread
        } catch (_: Exception) {
            stopAudioCapture()
        }
    }

    private fun stopAudioCapture() {
        audioRunning.set(false)
        val rec = audioRecord
        audioRecord = null
        try {
            rec?.stop()
        } catch (_: Exception) {
        }
        try {
            audioThread?.join(400)
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
        }
        audioThread = null
        try {
            rec?.release()
        } catch (_: Exception) {
        }
    }

    private fun emitState() {
        onStateChanged(
            CastMeta(
                mode = "mirror",
                title = "Phone Screen Mirror",
                channel = "AMOLED Blackout Ready",
                durationMs = 0L,
                positionMs = 0L,
                playing = true,
                width = currentWidth,
                height = currentHeight,
                fps = currentFps,
                results = emptyList()
            )
        )
    }
}
