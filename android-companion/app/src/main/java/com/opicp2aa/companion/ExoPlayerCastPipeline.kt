package com.opicp2aa.companion

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.view.Surface
import androidx.annotation.OptIn
import androidx.media3.common.AudioAttributes
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.audio.AudioProcessor
import androidx.media3.common.audio.BaseAudioProcessor
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.okhttp.OkHttpDataSource
import androidx.media3.exoplayer.DefaultRenderersFactory
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.audio.AudioSink
import androidx.media3.exoplayer.audio.DefaultAudioSink
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory
import androidx.media3.exoplayer.source.MergingMediaSource
import okhttp3.Call
import okhttp3.OkHttpClient
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.math.roundToInt

/**
 * Mode 1: Screen-Off Pocket YouTube Cast pipeline.
 *
 * Uses Media3 ExoPlayer bound to cellular [OkHttpClient] rendering video directly into a hardware
 * H.264 Baseline (`KEY_MAX_B_FRAMES = 0`) offscreen [Surface] so turning OFF and locking the phone
 * screen keeps video + 48 kHz stereo PCM audio streaming continuously to `192.168.50.1:5290`.
 */
@OptIn(UnstableApi::class)
class ExoPlayerCastPipeline(
    context: Context,
    private val httpClientProvider: () -> OkHttpClient,
    private val onVideoFrame: (flags: Int, ptsUs: Long, annexB: ByteArray) -> Unit,
    private val onAudioPcm: (ptsUs: Long, pcmS16Le48kStereo: ByteArray) -> Unit,
    private val onStateChanged: (CastMeta) -> Unit,
    private val onError: (String) -> Unit
) {
    private val appContext = context.applicationContext
    private val mainHandler = Handler(Looper.getMainLooper())

    private var encoder: H264SurfaceEncoder? = null
    private var encoderSurface: Surface? = null
    private var player: ExoPlayer? = null
    private var currentStream: ResolvedStream? = null
    private var currentWidth: Int = 800
    private var currentHeight: Int = 480
    private var currentFps: Int = 30
    private var searchResults: List<CastSearchResult> = emptyList()

    private val teeAudioProcessor = TeeAudioProcessor { ptsUs, pcmBytes ->
        onAudioPcm(ptsUs, pcmBytes)
    }

    private val stateTicker = object : Runnable {
        override fun run() {
            if (player != null) {
                emitState()
                mainHandler.postDelayed(this, 1000L)
            }
        }
    }

    fun start(
        stream: ResolvedStream,
        width: Int = 800,
        height: Int = 480,
        fps: Int = 30,
        results: List<CastSearchResult> = searchResults
    ) {
        searchResults = results
        mainHandler.post {
            stopInternal()
            currentStream = stream
            currentWidth = width
            currentHeight = height
            currentFps = fps

            try {
                val enc = H264SurfaceEncoder(
                    width = width,
                    height = height,
                    fps = fps,
                    onEncodedFrame = onVideoFrame
                )
                val surf = enc.start()
                encoder = enc
                encoderSurface = surf

                val renderersFactory = object : DefaultRenderersFactory(appContext) {
                    override fun buildAudioSink(
                        context: Context,
                        enableFloatOutput: Boolean,
                        enableAudioTrackPlaybackParams: Boolean
                    ): AudioSink {
                        return DefaultAudioSink.Builder(context)
                            .setAudioProcessors(arrayOf(teeAudioProcessor))
                            .build()
                    }
                }.setExtensionRendererMode(DefaultRenderersFactory.EXTENSION_RENDERER_MODE_OFF)

                val dynamicCallFactory = Call.Factory { req -> httpClientProvider().newCall(req) }
                val dataSourceFactory = OkHttpDataSource.Factory(dynamicCallFactory)
                    .setUserAgent(USER_AGENT)
                val mediaSourceFactory = DefaultMediaSourceFactory(dataSourceFactory)

                val exo = ExoPlayer.Builder(appContext, renderersFactory)
                    .setMediaSourceFactory(mediaSourceFactory)
                    .setLooper(Looper.getMainLooper())
                    .build()

                exo.setAudioAttributes(AudioAttributes.DEFAULT, false)
                exo.volume = 0f // Mute local phone speaker; TeeAudioProcessor taps full-scale PCM
                exo.setWakeMode(C.WAKE_MODE_NETWORK)
                exo.setVideoSurface(surf)
                exo.videoScalingMode = C.VIDEO_SCALING_MODE_SCALE_TO_FIT

                exo.addListener(object : Player.Listener {
                    override fun onIsPlayingChanged(isPlaying: Boolean) {
                        emitState()
                    }

                    override fun onPlaybackStateChanged(playbackState: Int) {
                        if (playbackState == Player.STATE_READY) {
                            encoder?.requestKeyframe()
                        }
                        emitState()
                    }

                    override fun onPlayerError(error: PlaybackException) {
                        onError("Playback error: ${error.errorCodeName}")
                    }
                })

                val audioUrl = stream.audioUrl
                if (!audioUrl.isNullOrBlank()) {
                    val vSource = mediaSourceFactory.createMediaSource(MediaItem.fromUri(stream.videoUrl))
                    val aSource = mediaSourceFactory.createMediaSource(MediaItem.fromUri(audioUrl))
                    exo.setMediaSource(MergingMediaSource(vSource, aSource))
                } else {
                    exo.setMediaItem(MediaItem.fromUri(stream.videoUrl))
                }

                exo.prepare()
                exo.playWhenReady = true
                player = exo
                emitState()
                mainHandler.postDelayed(stateTicker, 1000L)
            } catch (e: Exception) {
                stopInternal()
                onError("ExoPlayer pipeline failed: ${e.message ?: "unknown"}")
            }
        }
    }

    fun updateSearchResults(results: List<CastSearchResult>) {
        searchResults = results
        mainHandler.post { emitState() }
    }

    fun play() {
        mainHandler.post {
            player?.play()
            emitState()
        }
    }

    fun pause() {
        mainHandler.post {
            player?.pause()
            emitState()
        }
    }

    fun togglePlayPause() {
        mainHandler.post {
            val exo = player ?: return@post
            if (exo.isPlaying) exo.pause() else exo.play()
            emitState()
        }
    }

    fun seekRelative(deltaMs: Long) {
        mainHandler.post {
            val exo = player ?: return@post
            val dur = exo.duration.takeIf { it > 0 && it != C.TIME_UNSET } ?: Long.MAX_VALUE
            val target = (exo.currentPosition + deltaMs).coerceIn(0L, dur)
            exo.seekTo(target)
            encoder?.requestKeyframe()
            emitState()
        }
    }

    fun seekTo(positionMs: Long) {
        mainHandler.post {
            val exo = player ?: return@post
            val dur = exo.duration.takeIf { it > 0 && it != C.TIME_UNSET } ?: Long.MAX_VALUE
            val target = positionMs.coerceIn(0L, dur)
            exo.seekTo(target)
            encoder?.requestKeyframe()
            emitState()
        }
    }

    /**
     * Handles MG3 head-unit touch actions in Mode 1 (`up` triggers left -10s, center play/pause,
     * right +10s, or bottom scrub bar seek).
     */
    fun handleTouch(action: String, normX: Float, normY: Float) {
        if (action != "up") return
        val x = normX.coerceIn(0f, 1f)
        val y = normY.coerceIn(0f, 1f)
        mainHandler.post {
            val exo = player ?: return@post
            if (y >= 0.82f) {
                val dur = exo.duration.takeIf { it > 0 && it != C.TIME_UNSET }
                    ?: currentStream?.durationMs?.takeIf { it > 0 }
                    ?: 0L
                if (dur > 0L) {
                    seekTo((x * dur).toLong())
                    return@post
                }
            }
            when {
                x < 0.33f -> seekRelative(-10_000L)
                x > 0.67f -> seekRelative(10_000L)
                else -> togglePlayPause()
            }
        }
    }

    fun requestKeyframe() {
        mainHandler.post { encoder?.requestKeyframe() }
    }

    fun stop() {
        mainHandler.post { stopInternal() }
    }

    private fun stopInternal() {
        mainHandler.removeCallbacks(stateTicker)
        try {
            player?.setVideoSurface(null)
            player?.release()
        } catch (_: Exception) {
        }
        player = null
        encoder?.stop()
        encoder = null
        try {
            encoderSurface?.release()
        } catch (_: Exception) {
        }
        encoderSurface = null
        teeAudioProcessor.resetTimeline()
    }

    private fun emitState() {
        val stream = currentStream ?: return
        val exo = player
        val dur = exo?.duration?.takeIf { it > 0 && it != C.TIME_UNSET } ?: stream.durationMs
        val pos = exo?.currentPosition?.coerceAtLeast(0L) ?: 0L
        val playing = exo?.isPlaying == true
        onStateChanged(
            CastMeta(
                mode = "youtube",
                title = stream.title,
                channel = stream.channel,
                durationMs = dur,
                positionMs = pos,
                playing = playing,
                width = currentWidth,
                height = currentHeight,
                fps = currentFps,
                results = searchResults
            )
        )
    }

    /**
     * Custom Media3 [BaseAudioProcessor] that taps decoded PCM, converts to 48 kHz 2-ch stereo
     * `s16le`, and forwards chunks while passing audio downstream to keep ExoPlayer's media clock
     * running at 1x real-time.
     */
    private class TeeAudioProcessor(
        private val onAudioChunk: (ptsUs: Long, pcmBytes: ByteArray) -> Unit
    ) : BaseAudioProcessor() {
        private var inSampleRate = 48_000
        private var inChannels = 2
        private var emittedOutputFrames = 0L

        fun resetTimeline() {
            emittedOutputFrames = 0L
        }

        override fun onConfigure(
            inputAudioFormat: AudioProcessor.AudioFormat
        ): AudioProcessor.AudioFormat {
            if (inputAudioFormat.encoding != C.ENCODING_PCM_16BIT) {
                throw AudioProcessor.UnhandledAudioFormatException(inputAudioFormat)
            }
            inSampleRate = inputAudioFormat.sampleRate.coerceAtLeast(8000)
            inChannels = inputAudioFormat.channelCount.coerceAtLeast(1)
            return inputAudioFormat
        }

        override fun queueInput(inputBuffer: ByteBuffer) {
            val remaining = inputBuffer.remaining()
            if (remaining <= 0) return

            val dup = inputBuffer.duplicate().order(ByteOrder.LITTLE_ENDIAN)
            val rawCopy = ByteArray(remaining)
            dup.get(rawCopy)

            // Pass through unchanged to local silent AudioTrack for 1x A/V clock pacing
            val outBuf = replaceOutputBuffer(remaining)
            outBuf.put(rawCopy)
            outBuf.flip()
            inputBuffer.position(inputBuffer.limit())

            val pcm48kStereo = convertTo48kStereoS16Le(rawCopy, inSampleRate, inChannels)
            if (pcm48kStereo.isNotEmpty()) {
                val ptsUs = (emittedOutputFrames * 1_000_000L) / 48_000L
                emittedOutputFrames += (pcm48kStereo.size / 4).toLong()
                onAudioChunk(ptsUs, pcm48kStereo)
            }
        }

        private fun convertTo48kStereoS16Le(
            src: ByteArray,
            sampleRate: Int,
            channels: Int
        ): ByteArray {
            if (sampleRate == 48_000 && channels == 2) {
                return src
            }
            val bytesPerInFrame = channels * 2
            val inFrames = src.size / bytesPerInFrame
            if (inFrames <= 0) return ByteArray(0)

            val inBuf = ByteBuffer.wrap(src).order(ByteOrder.LITTLE_ENDIAN)
            val stereoIn = ShortArray(inFrames * 2)
            for (i in 0 until inFrames) {
                val base = i * channels
                val l = inBuf.getShort(base * 2)
                val r = if (channels >= 2) inBuf.getShort((base + 1) * 2) else l
                stereoIn[i * 2] = l
                stereoIn[i * 2 + 1] = r
            }

            if (sampleRate == 48_000) {
                val out = ByteArray(inFrames * 4)
                ByteBuffer.wrap(out).order(ByteOrder.LITTLE_ENDIAN).asShortBuffer().put(stereoIn)
                return out
            }

            val outFrames = ((inFrames.toLong() * 48_000L) / sampleRate).toInt().coerceAtLeast(1)
            val out = ByteArray(outFrames * 4)
            val outShort = ByteBuffer.wrap(out).order(ByteOrder.LITTLE_ENDIAN).asShortBuffer()
            val ratio = (inFrames - 1).toDouble() / outFrames.coerceAtLeast(1).toDouble()
            for (o in 0 until outFrames) {
                val pos = o * ratio
                val idx0 = pos.toInt().coerceIn(0, inFrames - 1)
                val idx1 = (idx0 + 1).coerceIn(0, inFrames - 1)
                val frac = pos - idx0
                val l = ((1.0 - frac) * stereoIn[idx0 * 2] + frac * stereoIn[idx1 * 2]).roundToInt()
                    .coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt()).toShort()
                val r = ((1.0 - frac) * stereoIn[idx0 * 2 + 1] + frac * stereoIn[idx1 * 2 + 1])
                    .roundToInt()
                    .coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt()).toShort()
                outShort.put(l)
                outShort.put(r)
            }
            return out
        }
    }

    companion object {
        private const val USER_AGENT =
            "Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Mobile Safari/537.36"
    }
}
