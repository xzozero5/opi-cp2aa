package com.opicp2aa.companion

import org.junit.Assert.assertEquals
import org.junit.Test

class YoutubeUrlParserTest {

    @Test
    fun extractsStandardWatchUrls() {
        assertEquals(
            ParsedMediaInput.YouTubeVideo("dQw4w9WgXcQ"),
            YoutubeUrlParser.parse("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
        )
        assertEquals(
            ParsedMediaInput.YouTubeVideo("dQw4w9WgXcQ"),
            YoutubeUrlParser.parse("https://m.youtube.com/watch?list=PL123&v=dQw4w9WgXcQ&t=42s")
        )
        assertEquals(
            ParsedMediaInput.YouTubeVideo("jfKfPfyJRdk"),
            YoutubeUrlParser.parse("https://music.youtube.com/watch?v=jfKfPfyJRdk&si=abc")
        )
    }

    @Test
    fun extractsShortLinksShortsLiveEmbedAndShareText() {
        assertEquals(
            ParsedMediaInput.YouTubeVideo("dQw4w9WgXcQ"),
            YoutubeUrlParser.parse("https://youtu.be/dQw4w9WgXcQ?si=share123")
        )
        assertEquals(
            ParsedMediaInput.YouTubeVideo("AbCdEf_12-3"),
            YoutubeUrlParser.parse("https://www.youtube.com/shorts/AbCdEf_12-3?feature=share")
        )
        assertEquals(
            ParsedMediaInput.YouTubeVideo("1234567890a"),
            YoutubeUrlParser.parse("https://www.youtube.com/live/1234567890a")
        )
        assertEquals(
            ParsedMediaInput.YouTubeVideo("ZyXwVuTsRqP"),
            YoutubeUrlParser.parse("https://www.youtube-nocookie.com/embed/ZyXwVuTsRqP")
        )
        assertEquals(
            ParsedMediaInput.YouTubeVideo("jfKfPfyJRdk"),
            YoutubeUrlParser.parse("lofi hip hop radio https://youtu.be/jfKfPfyJRdk?si=test")
        )
    }

    @Test
    fun acceptsRawElevenCharVideoId() {
        assertEquals(
            ParsedMediaInput.YouTubeVideo("dQw4w9WgXcQ"),
            YoutubeUrlParser.parse("  dQw4w9WgXcQ  ")
        )
    }

    @Test
    fun recognizesDirectStreamUrls() {
        assertEquals(
            ParsedMediaInput.DirectStream("https://cdn.example.com/live/master.m3u8"),
            YoutubeUrlParser.parse("https://cdn.example.com/live/master.m3u8")
        )
        assertEquals(
            ParsedMediaInput.DirectStream("http://192.168.50.50:8080/clip.mp4"),
            YoutubeUrlParser.parse("http://192.168.50.50:8080/clip.mp4")
        )
    }

    @Test
    fun acceptsBareDomainWithoutScheme() {
        assertEquals(
            ParsedMediaInput.YouTubeVideo("dQw4w9WgXcQ"),
            YoutubeUrlParser.parse("youtu.be/dQw4w9WgXcQ")
        )
        assertEquals(
            ParsedMediaInput.YouTubeVideo("dQw4w9WgXcQ"),
            YoutubeUrlParser.parse("youtube.com/watch?v=dQw4w9WgXcQ")
        )
    }

    @Test
    fun fallsBackToSearchQuery() {
        assertEquals(
            ParsedMediaInput.SearchQuery("2019 MG3 review"),
            YoutubeUrlParser.parse("2019 MG3 review")
        )
        assertEquals(
            ParsedMediaInput.SearchQuery(""),
            YoutubeUrlParser.parse("   ")
        )
    }
}
