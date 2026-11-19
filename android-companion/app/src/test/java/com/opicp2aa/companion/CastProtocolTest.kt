package com.opicp2aa.companion

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream

class CastProtocolTest {

    @Test
    fun headerEncodingMatchesBigEndianWireContract() {
        val header = CastProtocol.encodeHeader(
            kind = CastProtocol.KIND_VIDEO,
            flags = CastProtocol.FLAG_IDR,
            ptsUs = 0x0102030405060708L,
            payloadLen = 0x00010203
        )
        assertEquals(16, header.size)
        assertEquals(0xC2.toByte(), header[0])
        assertEquals(0xAA.toByte(), header[1])
        assertEquals(0x02.toByte(), header[2])
        assertEquals(0x01.toByte(), header[3])
        assertArrayEquals(
            byteArrayOf(0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08),
            header.copyOfRange(4, 12)
        )
        assertArrayEquals(
            byteArrayOf(0x00, 0x01, 0x02, 0x03),
            header.copyOfRange(12, 16)
        )
    }

    @Test
    fun writeAndReadMultiFrameStreamRoundTripsCleanly() {
        val meta = CastMeta(
            mode = "youtube",
            title = "OPi-CP2AA Test",
            channel = "TestCh",
            durationMs = 123_000L,
            positionMs = 45_000L,
            playing = true,
            width = 800,
            height = 480,
            fps = 30,
            results = listOf(CastSearchResult("dQw4w9WgXcQ", "Song", "Artist", "3:33"))
        )
        val out = ByteArrayOutputStream()
        CastProtocol.writeFrame(
            out,
            CastProtocol.KIND_META,
            0,
            0L,
            CastProtocol.encodeMetaPayload(meta)
        )
        CastProtocol.writeFrame(out, CastProtocol.KIND_KEEPALIVE)
        CastProtocol.writeFrame(
            out,
            CastProtocol.KIND_AUDIO,
            0,
            33_333L,
            byteArrayOf(1, 2, 3, 4)
        )

        val input = ByteArrayInputStream(out.toByteArray())
        val f1 = CastProtocol.readFrame(input)!!
        assertEquals(CastProtocol.KIND_META, f1.kind)
        val decodedMeta = CastProtocol.decodeMetaPayload(f1.payload)
        assertEquals(meta, decodedMeta)

        val f2 = CastProtocol.readFrame(input)!!
        assertEquals(CastProtocol.KIND_KEEPALIVE, f2.kind)
        assertEquals(0, f2.payload.size)

        val f3 = CastProtocol.readFrame(input)!!
        assertEquals(CastProtocol.KIND_AUDIO, f3.kind)
        assertEquals(33_333L, f3.ptsUs)
        assertArrayEquals(byteArrayOf(1, 2, 3, 4), f3.payload)

        assertNull(CastProtocol.readFrame(input))
    }

    @Test(expected = CastProtocol.ProtocolException::class)
    fun invalidMagicThrowsProtocolException() {
        val bad = byteArrayOf(
            0xDE.toByte(), 0xAD.toByte(), 0x04, 0x00,
            0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0
        )
        CastProtocol.readFrame(ByteArrayInputStream(bad))
    }

    @Test(expected = IllegalArgumentException::class)
    fun oversizedPayloadRejected() {
        CastProtocol.encodeHeader(
            kind = CastProtocol.KIND_VIDEO,
            flags = 0,
            ptsUs = 0L,
            payloadLen = CastProtocol.MAX_PAYLOAD_LEN + 1
        )
    }

    @Test
    fun parsesAllControlCommands() {
        val touch = CastProtocol.parseControlCommand(
            """{"cmd":"touch","action":"move","x":0.25,"y":0.75}""".toByteArray()
        )
        assertEquals(ControlCommand.Touch("move", 0.25f, 0.75f), touch)

        assertEquals(
            ControlCommand.PlayPause,
            CastProtocol.parseControlCommand("""{"cmd":"play_pause"}""".toByteArray())
        )
        assertEquals(
            ControlCommand.Play,
            CastProtocol.parseControlCommand("""{"cmd":"play"}""".toByteArray())
        )
        assertEquals(
            ControlCommand.Pause,
            CastProtocol.parseControlCommand("""{"cmd":"pause"}""".toByteArray())
        )
        assertEquals(
            ControlCommand.Stop,
            CastProtocol.parseControlCommand("""{"cmd":"stop"}""".toByteArray())
        )
        assertEquals(
            ControlCommand.SeekRel(-10_000L),
            CastProtocol.parseControlCommand("""{"cmd":"seek_rel","delta_ms":-10000}""".toByteArray())
        )
        assertEquals(
            ControlCommand.SeekTo(60_000L),
            CastProtocol.parseControlCommand("""{"cmd":"seek_to","position_ms":60000}""".toByteArray())
        )
        assertEquals(
            ControlCommand.PlayUrl("https://youtu.be/dQw4w9WgXcQ"),
            CastProtocol.parseControlCommand(
                """{"cmd":"play_url","url":"https://youtu.be/dQw4w9WgXcQ"}""".toByteArray()
            )
        )
        assertEquals(
            ControlCommand.Search("lofi beats"),
            CastProtocol.parseControlCommand("""{"cmd":"search","query":"lofi beats"}""".toByteArray())
        )
        assertEquals(
            ControlCommand.Unknown("future_op"),
            CastProtocol.parseControlCommand("""{"cmd":"future_op","foo":1}""".toByteArray())
        )

        val encoded = CastProtocol.encodeControlCommand(ControlCommand.SeekRel(-10_000L))
        assertEquals(ControlCommand.SeekRel(-10_000L), CastProtocol.parseControlCommand(encoded))
    }

    @Test
    fun metaJsonContainsExactWireKeys() {
        val raw = CastProtocol.encodeMetaPayload(
            CastMeta(
                mode = "mirror",
                title = "Mirror",
                channel = "OLED",
                durationMs = 0L,
                positionMs = 0L,
                playing = true,
                width = 1280,
                height = 720,
                fps = 30
            )
        ).toString(Charsets.UTF_8)
        assertTrue(raw.contains("\"mode\":\"mirror\""))
        assertTrue(raw.contains("\"duration_ms\":0"))
        assertTrue(raw.contains("\"position_ms\":0"))
        assertTrue(raw.contains("\"playing\":true"))
        assertTrue(raw.contains("\"width\":1280"))
        assertTrue(raw.contains("\"height\":720"))
        assertTrue(raw.contains("\"fps\":30"))
        assertTrue(raw.contains("\"results\":[]"))
    }

    @Test
    fun annexBNalProcessorCachesSpsPpsAndPrependsBeforeIdr() {
        val proc = AnnexBNalProcessor()
        // 3-byte start code SPS + 4-byte start code PPS
        val spsPps = byteArrayOf(
            0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1E,
            0x00, 0x00, 0x00, 0x01, 0x68, 0xCE.toByte(), 0x3C, 0x80.toByte()
        )
        val cfgOut = proc.process(spsPps, isCodecConfigHint = true)
        assertEquals(CastProtocol.FLAG_CODEC_CONFIG, cfgOut.flags)
        assertTrue(proc.hasCodecConfig())

        // Bare IDR without inline SPS/PPS -> must prepend cached SPS + PPS in Annex-B 00 00 00 01
        val bareIdr = byteArrayOf(0x00, 0x00, 0x00, 0x01, 0x65, 0x88.toByte(), 0x84.toByte())
        val idrOut = proc.process(bareIdr, isKeyFrameHint = true)
        assertEquals(CastProtocol.FLAG_IDR, idrOut.flags)
        val split = AnnexBNalProcessor.splitAnnexB(idrOut.annexB)
        assertEquals(3, split.size)
        assertEquals(7, split[0][0].toInt() and 0x1F)
        assertEquals(8, split[1][0].toInt() and 0x1F)
        assertEquals(5, split[2][0].toInt() and 0x1F)

        // Regular P-frame -> no SPS/PPS prepended, flags == 0
        val pFrame = byteArrayOf(0x00, 0x00, 0x00, 0x01, 0x41, 0x9A.toByte())
        val pOut = proc.process(pFrame)
        assertEquals(0, pOut.flags)
        assertEquals(1, AnnexBNalProcessor.splitAnnexB(pOut.annexB).size)
    }

    @Test
    fun monotonicPtsTrackerNeverGoesBackwards() {
        val tracker = MonotonicPtsTracker()
        assertEquals(0L, tracker.next(0L))
        assertEquals(33_333L, tracker.next(33_333L))
        assertEquals(33_334L, tracker.next(10_000L))
        assertEquals(33_335L, tracker.next(33_334L))
    }
}
