package com.opicp2aa.companion

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Bundle
import android.view.Surface
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Shared hardware H.264 Baseline (`KEY_MAX_B_FRAMES = 0`, Annex-B) Surface-to-byte-stream encoder
 * used by both Mode 1 ([ExoPlayerCastPipeline]) and Mode 2 ([MirrorCastPipeline]).
 */
class H264SurfaceEncoder(
    val width: Int,
    val height: Int,
    val fps: Int = 30,
    private val bitrateBps: Int = if (width >= 1280) 4_000_000 else 2_400_000,
    private val onEncodedFrame: (flags: Int, ptsUs: Long, annexB: ByteArray) -> Unit
) {
    private var codec: MediaCodec? = null
    private var surface: Surface? = null
    private var drainThread: Thread? = null
    private val running = AtomicBoolean(false)
    private val nalProcessor = AnnexBNalProcessor()
    private val ptsTracker = MonotonicPtsTracker()

    fun start(): Surface {
        check(!running.get()) { "Encoder already running" }
        nalProcessor.reset()
        ptsTracker.reset()

        val mc = createAndConfigureCodec()
        val inputSurface = mc.createInputSurface()
        mc.start()

        codec = mc
        surface = inputSurface
        running.set(true)

        val thread = Thread({ drainLoop(mc) }, "cp2aa-h264-drain")
        thread.isDaemon = true
        thread.start()
        drainThread = thread

        return inputSurface
    }

    fun requestKeyframe() {
        val mc = codec ?: return
        if (!running.get()) return
        try {
            val params = Bundle().apply {
                putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
            }
            mc.setParameters(params)
        } catch (_: Exception) {
        }
    }

    fun stop() {
        if (!running.getAndSet(false)) return
        val mc = codec
        codec = null
        try {
            mc?.signalEndOfInputStream()
        } catch (_: Exception) {
        }
        try {
            drainThread?.join(500)
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
        }
        drainThread = null
        try {
            mc?.stop()
        } catch (_: Exception) {
        }
        try {
            mc?.release()
        } catch (_: Exception) {
        }
        try {
            surface?.release()
        } catch (_: Exception) {
        }
        surface = null
    }

    private fun createAndConfigureCodec(): MediaCodec {
        val candidates = listOf(
            buildFormat(includeProfileLevel = true, includeMaxBFrames = true),
            buildFormat(includeProfileLevel = false, includeMaxBFrames = true),
            buildFormat(includeProfileLevel = false, includeMaxBFrames = false)
        )
        var lastError: Exception? = null
        for (fmt in candidates) {
            val mc = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            try {
                mc.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                return mc
            } catch (e: Exception) {
                lastError = e
                try {
                    mc.release()
                } catch (_: Exception) {
                }
            }
        }
        throw IllegalStateException("Failed to configure hardware H.264 encoder", lastError)
    }

    private fun buildFormat(includeProfileLevel: Boolean, includeMaxBFrames: Boolean): MediaFormat {
        return MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height).apply {
            setInteger(
                MediaFormat.KEY_COLOR_FORMAT,
                MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface
            )
            setInteger(MediaFormat.KEY_BIT_RATE, bitrateBps)
            setInteger(MediaFormat.KEY_FRAME_RATE, fps)
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
            setInteger(
                MediaFormat.KEY_BITRATE_MODE,
                MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR
            )
            if (includeMaxBFrames) {
                setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
            }
            if (includeProfileLevel) {
                setInteger(
                    MediaFormat.KEY_PROFILE,
                    MediaCodecInfo.CodecProfileLevel.AVCProfileBaseline
                )
                setInteger(
                    MediaFormat.KEY_LEVEL,
                    MediaCodecInfo.CodecProfileLevel.AVCLevel31
                )
            }
        }
    }

    private fun drainLoop(mc: MediaCodec) {
        val info = MediaCodec.BufferInfo()
        while (running.get()) {
            val index = try {
                mc.dequeueOutputBuffer(info, 25_000L)
            } catch (_: Exception) {
                break
            }
            when {
                index == MediaCodec.INFO_TRY_AGAIN_LATER -> Unit
                index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                    // Extract csd-0 / csd-1 if vendor encoder placed SPS/PPS in outputFormat
                    try {
                        val fmt = mc.outputFormat
                        emitCsdIfPresent(fmt.getByteBuffer("csd-0"))
                        emitCsdIfPresent(fmt.getByteBuffer("csd-1"))
                    } catch (_: Exception) {
                    }
                }
                index >= 0 -> {
                    try {
                        if (info.size > 0) {
                            val buf = mc.getOutputBuffer(index)
                            if (buf != null) {
                                buf.position(info.offset)
                                buf.limit(info.offset + info.size)
                                val raw = ByteArray(info.size)
                                buf.get(raw)

                                val isConfig =
                                    (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                                val isKey =
                                    (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0

                                val processed = nalProcessor.process(
                                    rawAnnexB = raw,
                                    isCodecConfigHint = isConfig,
                                    isKeyFrameHint = isKey
                                )
                                if (processed.annexB.isNotEmpty() &&
                                    processed.annexB.size <= CastProtocol.MAX_PAYLOAD_LEN
                                ) {
                                    val ptsUs = if (processed.flags == CastProtocol.FLAG_CODEC_CONFIG) {
                                        0L
                                    } else {
                                        ptsTracker.next(info.presentationTimeUs)
                                    }
                                    onEncodedFrame(processed.flags, ptsUs, processed.annexB)
                                }
                            }
                        }
                    } finally {
                        try {
                            mc.releaseOutputBuffer(index, false)
                        } catch (_: Exception) {
                        }
                    }
                    if ((info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0) {
                        break
                    }
                }
            }
        }
    }

    private fun emitCsdIfPresent(csd: ByteBuffer?) {
        if (csd == null || !csd.hasRemaining()) return
        val dup = csd.duplicate()
        val bytes = ByteArray(dup.remaining())
        dup.get(bytes)
        val processed = nalProcessor.process(bytes, isCodecConfigHint = true, isKeyFrameHint = false)
        if (processed.annexB.isNotEmpty()) {
            onEncodedFrame(CastProtocol.FLAG_CODEC_CONFIG, 0L, processed.annexB)
        }
    }
}
