package com.opicp2aa.companion

import kotlinx.serialization.ExperimentalSerializationApi
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.doubleOrNull
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.longOrNull
import java.io.ByteArrayOutputStream
import java.io.EOFException
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * Clean-room implementation of the frozen OPi-CP2AA `0xC2AA` TCP Direct Cast wire contract
 * (`192.168.50.1:5290`).
 *
 * All multi-byte header fields are Big-Endian (`[16B]` header + `payload_len` bytes).
 */
object CastProtocol {
    const val DEFAULT_HOST = "192.168.50.1"
    const val DEFAULT_PORT = 5290
    const val HEADER_SIZE = 16
    const val MAGIC: Int = 0xC2AA
    const val MAX_PAYLOAD_LEN: Int = 2_097_152 // 2 MiB

    const val KIND_META: Int = 0x01
    const val KIND_VIDEO: Int = 0x02
    const val KIND_AUDIO: Int = 0x03
    const val KIND_KEEPALIVE: Int = 0x04
    const val KIND_CONTROL: Int = 0x10

    const val FLAG_IDR: Int = 0x01
    const val FLAG_CODEC_CONFIG: Int = 0x02

    @OptIn(ExperimentalSerializationApi::class)
    val json = Json {
        ignoreUnknownKeys = true
        encodeDefaults = true
        explicitNulls = false
    }

    data class Frame(
        val kind: Int,
        val flags: Int,
        val ptsUs: Long,
        val payload: ByteArray
    ) {
        override fun equals(other: Any?): Boolean {
            if (this === other) return true
            if (other !is Frame) return false
            return kind == other.kind &&
                flags == other.flags &&
                ptsUs == other.ptsUs &&
                payload.contentEquals(other.payload)
        }

        override fun hashCode(): Int {
            var result = kind
            result = 31 * result + flags
            result = 31 * result + ptsUs.hashCode()
            result = 31 * result + payload.contentHashCode()
            return result
        }
    }

    class ProtocolException(message: String) : IOException(message)

    fun encodeHeader(kind: Int, flags: Int, ptsUs: Long, payloadLen: Int): ByteArray {
        require(kind in 0..255) { "kind out of u8 range: $kind" }
        require(flags in 0..255) { "flags out of u8 range: $flags" }
        require(ptsUs >= 0L) { "ptsUs must be non-negative: $ptsUs" }
        require(payloadLen in 0..MAX_PAYLOAD_LEN) {
            "payloadLen $payloadLen exceeds max $MAX_PAYLOAD_LEN"
        }
        val buf = ByteBuffer.allocate(HEADER_SIZE).order(ByteOrder.BIG_ENDIAN)
        buf.putShort(MAGIC.toShort())
        buf.put(kind.toByte())
        buf.put(flags.toByte())
        buf.putLong(ptsUs)
        buf.putInt(payloadLen)
        return buf.array()
    }

    fun encodeFrame(
        kind: Int,
        flags: Int = 0,
        ptsUs: Long = 0L,
        payload: ByteArray = ByteArray(0)
    ): ByteArray {
        val header = encodeHeader(kind, flags, ptsUs, payload.size)
        val out = ByteArray(HEADER_SIZE + payload.size)
        System.arraycopy(header, 0, out, 0, HEADER_SIZE)
        if (payload.isNotEmpty()) {
            System.arraycopy(payload, 0, out, HEADER_SIZE, payload.size)
        }
        return out
    }

    @Throws(IOException::class)
    fun writeFrame(
        output: OutputStream,
        kind: Int,
        flags: Int = 0,
        ptsUs: Long = 0L,
        payload: ByteArray = ByteArray(0)
    ) {
        val header = encodeHeader(kind, flags, ptsUs, payload.size)
        output.write(header)
        if (payload.isNotEmpty()) {
            output.write(payload)
        }
    }

    /**
     * Reads one `0xC2AA` frame from [input]. Returns `null` on clean EOF before a frame starts.
     */
    @Throws(IOException::class)
    fun readFrame(input: InputStream): Frame? {
        val header = ByteArray(HEADER_SIZE)
        val first = input.read()
        if (first < 0) return null
        header[0] = first.toByte()
        readFully(input, header, 1, HEADER_SIZE - 1)

        val buf = ByteBuffer.wrap(header).order(ByteOrder.BIG_ENDIAN)
        val magic = buf.short.toInt() and 0xFFFF
        if (magic != MAGIC) {
            throw ProtocolException("Invalid 0xC2AA magic: 0x${magic.toString(16)}")
        }
        val kind = buf.get().toInt() and 0xFF
        val flags = buf.get().toInt() and 0xFF
        val ptsUs = buf.long
        val payloadLenLong = buf.int.toLong() and 0xFFFFFFFFL
        if (payloadLenLong > MAX_PAYLOAD_LEN.toLong()) {
            throw ProtocolException("Payload too large: $payloadLenLong > $MAX_PAYLOAD_LEN")
        }
        val payloadLen = payloadLenLong.toInt()
        val payload = ByteArray(payloadLen)
        if (payloadLen > 0) {
            readFully(input, payload, 0, payloadLen)
        }
        return Frame(kind = kind, flags = flags, ptsUs = ptsUs, payload = payload)
    }

    @Throws(IOException::class)
    private fun readFully(input: InputStream, dest: ByteArray, offset: Int, length: Int) {
        var read = 0
        while (read < length) {
            val n = input.read(dest, offset + read, length - read)
            if (n < 0) {
                throw EOFException("Unexpected EOF while reading frame ($read/$length)")
            }
            read += n
        }
    }

    fun encodeMetaPayload(meta: CastMeta): ByteArray =
        json.encodeToString(meta).toByteArray(Charsets.UTF_8)

    fun decodeMetaPayload(payload: ByteArray): CastMeta =
        json.decodeFromString(payload.toString(Charsets.UTF_8))

    fun encodeControlCommand(cmd: ControlCommand): ByteArray {
        val str = when (cmd) {
            is ControlCommand.Touch ->
                json.encodeToString(
                    WireControlJson(
                        cmd = "touch",
                        action = cmd.action,
                        x = cmd.x,
                        y = cmd.y
                    )
                )
            ControlCommand.PlayPause -> json.encodeToString(WireControlJson(cmd = "play_pause"))
            ControlCommand.Play -> json.encodeToString(WireControlJson(cmd = "play"))
            ControlCommand.Pause -> json.encodeToString(WireControlJson(cmd = "pause"))
            ControlCommand.Stop -> json.encodeToString(WireControlJson(cmd = "stop"))
            is ControlCommand.SeekRel ->
                json.encodeToString(WireControlJson(cmd = "seek_rel", deltaMs = cmd.deltaMs))
            is ControlCommand.SeekTo ->
                json.encodeToString(WireControlJson(cmd = "seek_to", positionMs = cmd.positionMs))
            is ControlCommand.PlayUrl ->
                json.encodeToString(WireControlJson(cmd = "play_url", url = cmd.url))
            is ControlCommand.Search ->
                json.encodeToString(WireControlJson(cmd = "search", query = cmd.query))
            is ControlCommand.Unknown ->
                json.encodeToString(WireControlJson(cmd = cmd.cmd))
        }
        return str.toByteArray(Charsets.UTF_8)
    }

    fun parseControlCommand(payload: ByteArray): ControlCommand {
        val text = payload.toString(Charsets.UTF_8).trim()
        val elem: JsonElement = json.parseToJsonElement(text)
        val obj = elem as? JsonObject
            ?: throw ProtocolException("Control payload is not a JSON object")
        val cmd = obj["cmd"]?.jsonPrimitive?.content
            ?: throw ProtocolException("Missing 'cmd' in control JSON")

        return when (cmd) {
            "touch" -> {
                val action = obj["action"]?.jsonPrimitive?.content ?: "down"
                val x = (obj["x"]?.jsonPrimitive?.doubleOrNull ?: 0.5).toFloat().coerceIn(0f, 1f)
                val y = (obj["y"]?.jsonPrimitive?.doubleOrNull ?: 0.5).toFloat().coerceIn(0f, 1f)
                ControlCommand.Touch(action = action, x = x, y = y)
            }
            "play_pause" -> ControlCommand.PlayPause
            "play" -> ControlCommand.Play
            "pause" -> ControlCommand.Pause
            "stop" -> ControlCommand.Stop
            "seek_rel" -> {
                val delta = obj["delta_ms"]?.jsonPrimitive?.longOrNull ?: 0L
                ControlCommand.SeekRel(delta)
            }
            "seek_to" -> {
                val pos = (obj["position_ms"]?.jsonPrimitive?.longOrNull ?: 0L).coerceAtLeast(0L)
                ControlCommand.SeekTo(pos)
            }
            "play_url" -> {
                val url = obj["url"]?.jsonPrimitive?.content.orEmpty()
                ControlCommand.PlayUrl(url)
            }
            "search" -> {
                val query = obj["query"]?.jsonPrimitive?.content.orEmpty()
                ControlCommand.Search(query)
            }
            else -> ControlCommand.Unknown(cmd)
        }
    }
}

@Serializable
data class CastSearchResult(
    @SerialName("video_id") val videoId: String,
    @SerialName("title") val title: String,
    @SerialName("channel") val channel: String = "",
    @SerialName("duration") val duration: String = ""
)

@Serializable
data class CastMeta(
    @SerialName("mode") val mode: String = "youtube",
    @SerialName("title") val title: String = "",
    @SerialName("channel") val channel: String = "",
    @SerialName("duration_ms") val durationMs: Long = 0L,
    @SerialName("position_ms") val positionMs: Long = 0L,
    @SerialName("playing") val playing: Boolean = false,
    @SerialName("width") val width: Int = 800,
    @SerialName("height") val height: Int = 480,
    @SerialName("fps") val fps: Int = 30,
    @SerialName("results") val results: List<CastSearchResult> = emptyList()
)

@Serializable
private data class WireControlJson(
    @SerialName("cmd") val cmd: String,
    @SerialName("action") val action: String? = null,
    @SerialName("x") val x: Float? = null,
    @SerialName("y") val y: Float? = null,
    @SerialName("delta_ms") val deltaMs: Long? = null,
    @SerialName("position_ms") val positionMs: Long? = null,
    @SerialName("url") val url: String? = null,
    @SerialName("query") val query: String? = null
)

sealed class ControlCommand {
    data class Touch(val action: String, val x: Float, val y: Float) : ControlCommand()
    data object PlayPause : ControlCommand()
    data object Play : ControlCommand()
    data object Pause : ControlCommand()
    data object Stop : ControlCommand()
    data class SeekRel(val deltaMs: Long) : ControlCommand()
    data class SeekTo(val positionMs: Long) : ControlCommand()
    data class PlayUrl(val url: String) : ControlCommand()
    data class Search(val query: String) : ControlCommand()
    data class Unknown(val cmd: String) : ControlCommand()
}

/**
 * Normalizes Annex-B H.264 NAL units from Android MediaCodec, caches latest SPS (type 7) and
 * PPS (type 8), and prepends cached SPS+PPS before every IDR frame when not already inline.
 */
class AnnexBNalProcessor {
    private var cachedSps: ByteArray? = null
    private var cachedPps: ByteArray? = null

    data class Output(val flags: Int, val annexB: ByteArray)

    fun reset() {
        cachedSps = null
        cachedPps = null
    }

    fun hasCodecConfig(): Boolean = cachedSps != null && cachedPps != null

    fun process(
        rawAnnexB: ByteArray,
        isCodecConfigHint: Boolean = false,
        isKeyFrameHint: Boolean = false
    ): Output {
        val nals = splitAnnexB(rawAnnexB)
        if (nals.isEmpty()) {
            val fallbackFlags = when {
                isCodecConfigHint -> CastProtocol.FLAG_CODEC_CONFIG
                isKeyFrameHint -> CastProtocol.FLAG_IDR
                else -> 0
            }
            return Output(fallbackFlags, rawAnnexB)
        }

        var hasSps = false
        var hasPps = false
        var hasIdr = false
        var hasVcl = false

        for (nal in nals) {
            if (nal.isEmpty()) continue
            when (nal[0].toInt() and 0x1F) {
                7 -> {
                    cachedSps = nal.copyOf()
                    hasSps = true
                }
                8 -> {
                    cachedPps = nal.copyOf()
                    hasPps = true
                }
                5 -> {
                    hasIdr = true
                    hasVcl = true
                }
                1, 2, 3, 4 -> {
                    hasVcl = true
                }
            }
        }

        val isIdr = hasIdr || (isKeyFrameHint && hasVcl)
        val out = ByteArrayOutputStream(rawAnnexB.size + 128)

        if (!hasVcl && (isCodecConfigHint || hasSps || hasPps)) {
            for (nal in nals) {
                writeStartCode(out)
                out.write(nal)
            }
            return Output(CastProtocol.FLAG_CODEC_CONFIG, out.toByteArray())
        }

        if (isIdr) {
            val sps = cachedSps
            val pps = cachedPps
            if (!hasSps && sps != null) {
                writeStartCode(out)
                out.write(sps)
            }
            if (!hasPps && pps != null) {
                writeStartCode(out)
                out.write(pps)
            }
        }

        for (nal in nals) {
            writeStartCode(out)
            out.write(nal)
        }

        val flags = if (isIdr) CastProtocol.FLAG_IDR else 0
        return Output(flags, out.toByteArray())
    }

    private fun writeStartCode(out: ByteArrayOutputStream) {
        out.write(0x00)
        out.write(0x00)
        out.write(0x00)
        out.write(0x01)
    }

    companion object {
        /**
         * Splits Annex-B (`00 00 01` or `00 00 00 01`) bytes into bare NAL units (without start codes).
         */
        fun splitAnnexB(data: ByteArray): List<ByteArray> {
            val starts = ArrayList<Pair<Int, Int>>()
            var i = 0
            while (i + 3 <= data.size) {
                if (data[i] == 0.toByte() && data[i + 1] == 0.toByte() && data[i + 2] == 1.toByte()) {
                    val scStart = if (i > 0 && data[i - 1] == 0.toByte()) i - 1 else i
                    starts.add(scStart to (i + 3))
                    i += 3
                } else {
                    i++
                }
            }
            if (starts.isEmpty()) return emptyList()

            val result = ArrayList<ByteArray>(starts.size)
            for (k in starts.indices) {
                val payloadStart = starts[k].second
                var payloadEnd = if (k + 1 < starts.size) starts[k + 1].first else data.size
                while (payloadEnd > payloadStart && data[payloadEnd - 1] == 0.toByte() && k + 1 < starts.size) {
                    payloadEnd--
                }
                if (payloadEnd > payloadStart) {
                    result.add(data.copyOfRange(payloadStart, payloadEnd))
                }
            }
            return result
        }
    }
}

/**
 * Ensures strictly monotonic non-negative microsecond timestamps for video/audio frames.
 */
class MonotonicPtsTracker {
    private var lastPtsUs: Long = -1L

    fun next(rawPtsUs: Long): Long {
        val clamped = rawPtsUs.coerceAtLeast(0L)
        val out = if (clamped <= lastPtsUs) lastPtsUs + 1L else clamped
        lastPtsUs = out
        return out
    }

    fun reset() {
        lastPtsUs = -1L
    }
}
