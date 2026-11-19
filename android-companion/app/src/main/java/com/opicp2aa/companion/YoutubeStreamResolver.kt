package com.opicp2aa.companion

import android.annotation.SuppressLint
import android.content.Context
import android.os.Handler
import android.os.Looper
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.intOrNull
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.longOrNull
import kotlinx.serialization.json.put
import kotlinx.serialization.json.putJsonObject
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import java.io.IOException
import java.net.URI
import java.net.URLDecoder

sealed class ParsedMediaInput {
    data class YouTubeVideo(val videoId: String) : ParsedMediaInput()
    data class DirectStream(val url: String) : ParsedMediaInput()
    data class SearchQuery(val query: String) : ParsedMediaInput()
}

/**
 * Pure-Kotlin clean-room URL / YouTube video ID parser (JVM unit-testable with zero Android deps).
 */
object YoutubeUrlParser {
    private val VIDEO_ID_REGEX = Regex("^[A-Za-z0-9_-]{11}$")
    private val URL_IN_TEXT_REGEX = Regex("https?://\\S+", RegexOption.IGNORE_CASE)

    fun isValidVideoId(id: String): Boolean = VIDEO_ID_REGEX.matches(id)

    fun parse(rawInput: String): ParsedMediaInput {
        val trimmed = rawInput.trim()
        if (trimmed.isEmpty()) {
            return ParsedMediaInput.SearchQuery("")
        }
        if (isValidVideoId(trimmed)) {
            return ParsedMediaInput.YouTubeVideo(trimmed)
        }

        val candidateUrl = extractFirstHttpUrl(trimmed)
        if (candidateUrl != null) {
            val ytId = extractYoutubeVideoId(candidateUrl)
            if (ytId != null) {
                return ParsedMediaInput.YouTubeVideo(ytId)
            }
            if (isDirectMediaOrNonYoutubeHttpUrl(candidateUrl)) {
                return ParsedMediaInput.DirectStream(candidateUrl)
            }
        }
        return ParsedMediaInput.SearchQuery(trimmed)
    }

    private val BARE_YT_REGEX = Regex(
        "^(?:www\\.|m\\.|music\\.)?(?:youtube\\.com|youtu\\.be|youtube-nocookie\\.com)/\\S+",
        RegexOption.IGNORE_CASE
    )

    fun extractFirstHttpUrl(text: String): String? {
        val match = URL_IN_TEXT_REGEX.find(text)
        if (match != null) {
            return match.value.trimEnd('.', ',', ')', ']', '"', '\'')
        }
        val bare = BARE_YT_REGEX.find(text.trim())
        if (bare != null) {
            return "https://" + bare.value.trimEnd('.', ',', ')', ']', '"', '\'')
        }
        return null
    }

    fun extractYoutubeVideoId(urlString: String): String? {
        val uri = try {
            URI(urlString.trim())
        } catch (_: Exception) {
            return null
        }
        val host = uri.host?.lowercase()?.removePrefix("www.")?.removePrefix("m.") ?: return null
        val path = uri.path.orEmpty()

        if (host == "youtu.be") {
            val seg = path.trimStart('/').substringBefore('/')
            return seg.takeIf { isValidVideoId(it) }
        }

        val isYoutubeHost = host == "youtube.com" ||
            host == "music.youtube.com" ||
            host == "youtube-nocookie.com"
        if (!isYoutubeHost) return null

        val queryParams = parseQueryParams(uri.rawQuery)
        queryParams["v"]?.takeIf { isValidVideoId(it) }?.let { return it }

        val segments = path.split('/').filter { it.isNotEmpty() }
        if (segments.size >= 2) {
            when (segments[0]) {
                "shorts", "live", "embed", "v" -> {
                    val candidate = segments[1]
                    if (isValidVideoId(candidate)) return candidate
                }
            }
        }
        return null
    }

    private fun isDirectMediaOrNonYoutubeHttpUrl(urlString: String): Boolean {
        val uri = try {
            URI(urlString)
        } catch (_: Exception) {
            return false
        }
        val scheme = uri.scheme?.lowercase() ?: return false
        if (scheme != "http" && scheme != "https") return false
        val host = uri.host?.lowercase()?.removePrefix("www.")?.removePrefix("m.") ?: return false
        val isYt = host == "youtube.com" ||
            host == "youtu.be" ||
            host == "music.youtube.com" ||
            host == "youtube-nocookie.com"
        if (!isYt) return true

        val lowerPath = uri.path.orEmpty().lowercase()
        return lowerPath.endsWith(".m3u8") ||
            lowerPath.endsWith(".mp4") ||
            lowerPath.endsWith(".mpd") ||
            lowerPath.endsWith(".webm")
    }

    private fun parseQueryParams(rawQuery: String?): Map<String, String> {
        if (rawQuery.isNullOrEmpty()) return emptyMap()
        val map = LinkedHashMap<String, String>()
        for (pair in rawQuery.split('&')) {
            val idx = pair.indexOf('=')
            if (idx > 0) {
                val k = decodeComponent(pair.substring(0, idx))
                val v = decodeComponent(pair.substring(idx + 1))
                map[k] = v
            }
        }
        return map
    }

    private fun decodeComponent(s: String): String = try {
        URLDecoder.decode(s, "UTF-8")
    } catch (_: Exception) {
        s
    }
}

data class ResolvedStream(
    val videoId: String?,
    val title: String,
    val channel: String,
    val durationMs: Long,
    val videoUrl: String,
    val audioUrl: String? = null,
    val isLive: Boolean = false
)

/**
 * Clean-room YouTube Innertube resolver & search client + main-thread hidden WebView fallback.
 * Routes HTTP calls over [DualNetworkManager.httpClient] (4G/5G cellular when connected to OPi AP).
 */
class YoutubeStreamResolver(
    private val context: Context,
    private val dualNetworkManager: DualNetworkManager
) {
    private val appContext = context.applicationContext
    private val json = CastProtocol.json

    private data class InnertubeProfile(
        val clientName: String,
        val clientVersion: String,
        val userAgent: String,
        val deviceMake: String? = null,
        val deviceModel: String? = null,
        val osName: String? = null,
        val osVersion: String? = null
    )

    private val playerProfiles = listOf(
        InnertubeProfile(
            clientName = "IOS",
            clientVersion = "19.45.4",
            userAgent = "com.google.ios.youtube/19.45.4 (iPhone16,2; U; CPU iOS 18_1_0 like Mac OS X)",
            deviceMake = "Apple",
            deviceModel = "iPhone16,2",
            osName = "iPhone",
            osVersion = "18.1.0.22B83"
        ),
        InnertubeProfile(
            clientName = "ANDROID_VR",
            clientVersion = "1.60.19",
            userAgent = "com.google.android.apps.youtube.vr.oculus/1.60.19 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
            deviceMake = "Oculus",
            deviceModel = "Quest 3",
            osName = "Android",
            osVersion = "12L"
        ),
        InnertubeProfile(
            clientName = "TVHTML5_SIMPLY_EMBEDDED_PLAYER",
            clientVersion = "2.0",
            userAgent = "Mozilla/5.0 (SMART-TV; Linux; Tizen 7.0) AppleWebKit/537.36 (KHTML, like Gecko) SamsungBrowser/6.0 TV Safari/537.36"
        ),
        InnertubeProfile(
            clientName = "ANDROID",
            clientVersion = "19.44.38",
            userAgent = "com.google.android.youtube/19.44.38 (Linux; U; Android 14) gzip",
            osName = "Android",
            osVersion = "14"
        )
    )

    suspend fun search(query: String): List<CastSearchResult> = withContext(Dispatchers.IO) {
        val trimmed = query.trim()
        if (trimmed.isEmpty()) return@withContext emptyList()

        val payload = buildJsonObject {
            putJsonObject("context") {
                putJsonObject("client") {
                    put("clientName", "WEB")
                    put("clientVersion", "2.20241118.01.00")
                    put("hl", "en")
                    put("gl", "US")
                }
            }
            put("query", trimmed)
        }.toString()

        val req = Request.Builder()
            .url("https://www.youtube.com/youtubei/v1/search?prettyPrint=false")
            .post(payload.toRequestBody(JSON_MEDIA_TYPE))
            .header("User-Agent", WEB_USER_AGENT)
            .header("Origin", "https://www.youtube.com")
            .header("Content-Type", "application/json")
            .build()

        dualNetworkManager.httpClient().newCall(req).execute().use { resp ->
            if (!resp.isSuccessful) {
                throw IOException("YouTube search failed with HTTP ${resp.code}")
            }
            val body = resp.body?.string().orEmpty()
            val root = json.parseToJsonElement(body)
            val results = ArrayList<CastSearchResult>()
            val seen = HashSet<String>()
            collectVideoRenderers(root, results, seen, limit = 10)
            results
        }
    }

    suspend fun resolveInput(rawInput: String, preferredMaxHeight: Int = 720): ResolvedStream {
        return when (val parsed = YoutubeUrlParser.parse(rawInput)) {
            is ParsedMediaInput.DirectStream -> ResolvedStream(
                videoId = null,
                title = parsed.url.substringAfterLast('/').ifBlank { "Direct Stream" },
                channel = "Direct Cast",
                durationMs = 0L,
                videoUrl = parsed.url,
                audioUrl = null,
                isLive = parsed.url.contains(".m3u8", ignoreCase = true)
            )
            is ParsedMediaInput.YouTubeVideo -> resolveVideo(parsed.videoId, preferredMaxHeight)
            is ParsedMediaInput.SearchQuery -> {
                val results = search(parsed.query)
                val first = results.firstOrNull()
                    ?: throw IOException("No YouTube results for '${parsed.query}'")
                resolveVideo(first.videoId, preferredMaxHeight)
            }
        }
    }

    suspend fun resolveVideo(videoId: String, preferredMaxHeight: Int = 720): ResolvedStream =
        withContext(Dispatchers.IO) {
            var lastError: String? = null
            for (profile in playerProfiles) {
                try {
                    val resolved = tryInnertubePlayer(videoId, profile, preferredMaxHeight)
                    if (resolved != null) return@withContext resolved
                } catch (e: Exception) {
                    lastError = e.message
                }
            }

            // Clean-room main-thread hidden WebView fallback
            val webViewResolved = resolveViaHiddenWebView(videoId)
            if (webViewResolved != null) {
                return@withContext webViewResolved
            }

            throw IOException(
                "Could not resolve playable H.264 stream for $videoId" +
                    (lastError?.let { " ($it)" } ?: "")
            )
        }

    private fun tryInnertubePlayer(
        videoId: String,
        profile: InnertubeProfile,
        preferredMaxHeight: Int
    ): ResolvedStream? {
        val bodyJson = buildJsonObject {
            putJsonObject("context") {
                putJsonObject("client") {
                    put("clientName", profile.clientName)
                    put("clientVersion", profile.clientVersion)
                    put("hl", "en")
                    put("gl", "US")
                    profile.deviceMake?.let { put("deviceMake", it) }
                    profile.deviceModel?.let { put("deviceModel", it) }
                    profile.osName?.let { put("osName", it) }
                    profile.osVersion?.let { put("osVersion", it) }
                }
                if (profile.clientName == "TVHTML5_SIMPLY_EMBEDDED_PLAYER") {
                    putJsonObject("thirdParty") {
                        put("embedUrl", "https://www.youtube.com/")
                    }
                }
            }
            put("videoId", videoId)
            put("contentCheckOk", true)
            put("racyCheckOk", true)
        }.toString()

        val req = Request.Builder()
            .url("https://www.youtube.com/youtubei/v1/player?prettyPrint=false")
            .post(bodyJson.toRequestBody(JSON_MEDIA_TYPE))
            .header("User-Agent", profile.userAgent)
            .header("Content-Type", "application/json")
            .build()

        dualNetworkManager.httpClient().newCall(req).execute().use { resp ->
            if (!resp.isSuccessful) return null
            val raw = resp.body?.string() ?: return null
            val root = json.parseToJsonElement(raw).jsonObject
            val playability = root["playabilityStatus"]?.jsonObject
                ?.get("status")?.jsonPrimitive?.contentOrNull
            if (playability != null && playability != "OK") {
                return null
            }

            val details = root["videoDetails"]?.jsonObject
            val title = details?.get("title")?.jsonPrimitive?.contentOrNull ?: "YouTube Video"
            val channel = details?.get("author")?.jsonPrimitive?.contentOrNull ?: "YouTube"
            val lengthSec = details?.get("lengthSeconds")?.jsonPrimitive?.longOrNull ?: 0L
            val isLive = details?.get("isLiveContent")?.jsonPrimitive?.contentOrNull == "true"

            val streamingData = root["streamingData"]?.jsonObject ?: return null
            val hlsUrl = streamingData["hlsManifestUrl"]?.jsonPrimitive?.contentOrNull

            // 1. Prefer adaptive H.264 (avc1) + AAC (mp4a) up to preferredMaxHeight (480p/720p)
            val adaptive = streamingData["adaptiveFormats"]?.jsonArray
            if (adaptive != null) {
                val bestVideo = pickBestAvcVideo(adaptive, preferredMaxHeight)
                val bestAudio = pickBestAacAudio(adaptive)
                if (bestVideo != null && bestAudio != null) {
                    return ResolvedStream(
                        videoId = videoId,
                        title = title,
                        channel = channel,
                        durationMs = lengthSec * 1000L,
                        videoUrl = bestVideo,
                        audioUrl = bestAudio,
                        isLive = isLive
                    )
                }
            }

            // 2. Fallback to progressive muxed MP4
            val formats = streamingData["formats"]?.jsonArray
            if (formats != null) {
                val progressive = pickBestProgressiveMp4(formats, preferredMaxHeight)
                if (progressive != null) {
                    return ResolvedStream(
                        videoId = videoId,
                        title = title,
                        channel = channel,
                        durationMs = lengthSec * 1000L,
                        videoUrl = progressive,
                        audioUrl = null,
                        isLive = isLive
                    )
                }
            }

            // 3. HLS manifest (live streams / iOS client)
            if (!hlsUrl.isNullOrBlank()) {
                return ResolvedStream(
                    videoId = videoId,
                    title = title,
                    channel = channel,
                    durationMs = lengthSec * 1000L,
                    videoUrl = hlsUrl,
                    audioUrl = null,
                    isLive = true
                )
            }
            return null
        }
    }

    private fun pickBestAvcVideo(formats: JsonArray, maxHeight: Int): String? {
        data class Candidate(val height: Int, val bitrate: Long, val url: String)
        val candidates = ArrayList<Candidate>()
        for (elem in formats) {
            val obj = elem as? JsonObject ?: continue
            val url = obj["url"]?.jsonPrimitive?.contentOrNull ?: continue
            val mime = obj["mimeType"]?.jsonPrimitive?.contentOrNull.orEmpty()
            if (!mime.contains("video/mp4", ignoreCase = true) ||
                !mime.contains("avc1", ignoreCase = true)
            ) {
                continue
            }
            val height = obj["height"]?.jsonPrimitive?.intOrNull ?: 0
            val bitrate = obj["bitrate"]?.jsonPrimitive?.longOrNull ?: 0L
            if (height > 0 && height <= maxHeight) {
                candidates.add(Candidate(height, bitrate, url))
            }
        }
        return candidates.maxWithOrNull(compareBy<Candidate> { it.height }.thenBy { it.bitrate })?.url
    }

    private fun pickBestAacAudio(formats: JsonArray): String? {
        data class Candidate(val bitrate: Long, val url: String)
        val candidates = ArrayList<Candidate>()
        for (elem in formats) {
            val obj = elem as? JsonObject ?: continue
            val url = obj["url"]?.jsonPrimitive?.contentOrNull ?: continue
            val mime = obj["mimeType"]?.jsonPrimitive?.contentOrNull.orEmpty()
            if (mime.contains("audio/mp4", ignoreCase = true) &&
                mime.contains("mp4a", ignoreCase = true)
            ) {
                val bitrate = obj["bitrate"]?.jsonPrimitive?.longOrNull ?: 0L
                candidates.add(Candidate(bitrate, url))
            }
        }
        return candidates.maxByOrNull { it.bitrate }?.url
    }

    private fun pickBestProgressiveMp4(formats: JsonArray, maxHeight: Int): String? {
        data class Candidate(val height: Int, val bitrate: Long, val url: String)
        val candidates = ArrayList<Candidate>()
        for (elem in formats) {
            val obj = elem as? JsonObject ?: continue
            val url = obj["url"]?.jsonPrimitive?.contentOrNull ?: continue
            val mime = obj["mimeType"]?.jsonPrimitive?.contentOrNull.orEmpty()
            if (mime.contains("video/mp4", ignoreCase = true)) {
                val height = obj["height"]?.jsonPrimitive?.intOrNull ?: 360
                val bitrate = obj["bitrate"]?.jsonPrimitive?.longOrNull ?: 0L
                if (height <= maxHeight) {
                    candidates.add(Candidate(height, bitrate, url))
                }
            }
        }
        return candidates.maxWithOrNull(compareBy<Candidate> { it.height }.thenBy { it.bitrate })?.url
            ?: formats.firstNotNullOfOrNull {
                (it as? JsonObject)?.get("url")?.jsonPrimitive?.contentOrNull
            }
    }

    /**
     * Main-thread hidden WebView fallback that loads `m.youtube.com/watch?v=...` and captures the
     * first playable `videoplayback` or `.m3u8` URL if Innertube clients fail.
     */
    @SuppressLint("SetJavaScriptEnabled")
    private suspend fun resolveViaHiddenWebView(videoId: String): ResolvedStream? {
        val deferred = CompletableDeferred<ResolvedStream?>()
        val mainHandler = Handler(Looper.getMainLooper())
        var webView: WebView? = null

        mainHandler.post {
            try {
                val wv = WebView(appContext)
                webView = wv
                wv.settings.apply {
                    javaScriptEnabled = true
                    domStorageEnabled = true
                    mediaPlaybackRequiresUserGesture = false
                    userAgentString = WEB_USER_AGENT
                    cacheMode = WebSettings.LOAD_NO_CACHE
                }

                var capturedVideoUrl: String? = null
                var capturedAudioUrl: String? = null
                var capturedTitle = "YouTube Video"

                wv.webViewClient = object : WebViewClient() {
                    override fun shouldInterceptRequest(
                        view: WebView?,
                        request: WebResourceRequest?
                    ): WebResourceResponse? {
                        val reqUrl = request?.url?.toString() ?: return null
                        if (!deferred.isCompleted) {
                            if (reqUrl.contains(".m3u8", ignoreCase = true)) {
                                deferred.complete(
                                    ResolvedStream(
                                        videoId = videoId,
                                        title = capturedTitle,
                                        channel = "YouTube",
                                        durationMs = 0L,
                                        videoUrl = reqUrl,
                                        isLive = true
                                    )
                                )
                            } else if (reqUrl.contains("googlevideo.com/videoplayback", ignoreCase = true)) {
                                val cleanUrl = stripRangeParam(reqUrl)
                                if (reqUrl.contains("mime=audio", ignoreCase = true)) {
                                    capturedAudioUrl = cleanUrl
                                } else if (reqUrl.contains("mime=video", ignoreCase = true)) {
                                    capturedVideoUrl = cleanUrl
                                } else {
                                    deferred.complete(
                                        ResolvedStream(
                                            videoId = videoId,
                                            title = capturedTitle,
                                            channel = "YouTube",
                                            durationMs = 0L,
                                            videoUrl = cleanUrl
                                        )
                                    )
                                }
                                val v = capturedVideoUrl
                                val a = capturedAudioUrl
                                if (v != null && a != null) {
                                    deferred.complete(
                                        ResolvedStream(
                                            videoId = videoId,
                                            title = capturedTitle,
                                            channel = "YouTube",
                                            durationMs = 0L,
                                            videoUrl = v,
                                            audioUrl = a
                                        )
                                    )
                                }
                            }
                        }
                        return super.shouldInterceptRequest(view, request)
                    }

                    override fun onPageFinished(view: WebView?, url: String?) {
                        view?.title?.takeIf { it.isNotBlank() }?.let {
                            capturedTitle = it.removeSuffix(" - YouTube").trim()
                        }
                        view?.evaluateJavascript(
                            "(function(){var v=document.querySelector('video');if(v){v.muted=true;v.play().catch(function(){});return v.currentSrc||v.src||'';}return '';})();"
                        ) { value ->
                            val cleaned = value?.trim('"')
                            if (!cleaned.isNullOrBlank() &&
                                !cleaned.startsWith("blob:") &&
                                cleaned.startsWith("http") &&
                                !deferred.isCompleted
                            ) {
                                deferred.complete(
                                    ResolvedStream(
                                        videoId = videoId,
                                        title = capturedTitle,
                                        channel = "YouTube",
                                        durationMs = 0L,
                                        videoUrl = cleaned
                                    )
                                )
                            }
                        }
                    }
                }

                wv.loadUrl("https://m.youtube.com/watch?v=$videoId")
            } catch (_: Exception) {
                if (!deferred.isCompleted) deferred.complete(null)
            }
        }

        return try {
            withTimeoutOrNull(12_000L) { deferred.await() }
        } finally {
            mainHandler.post {
                try {
                    webView?.stopLoading()
                    webView?.destroy()
                } catch (_: Exception) {
                }
            }
        }
    }

    private fun stripRangeParam(url: String): String =
        url.replace(Regex("[&?]range=[^&]+"), "")

    private fun collectVideoRenderers(
        elem: JsonElement,
        out: MutableList<CastSearchResult>,
        seen: MutableSet<String>,
        limit: Int
    ) {
        if (out.size >= limit) return
        when (elem) {
            is JsonObject -> {
                val renderer = elem["videoRenderer"] as? JsonObject
                if (renderer != null) {
                    val vid = renderer["videoId"]?.jsonPrimitive?.contentOrNull
                    if (vid != null && YoutubeUrlParser.isValidVideoId(vid) && seen.add(vid)) {
                        val title = extractText(renderer["title"]).ifBlank { vid }
                        val channel = extractText(renderer["ownerText"])
                            .ifBlank { extractText(renderer["longBylineText"]) }
                        val duration = extractText(renderer["lengthText"])
                        out.add(
                            CastSearchResult(
                                videoId = vid,
                                title = title,
                                channel = channel,
                                duration = duration
                            )
                        )
                    }
                }
                for (value in elem.values) {
                    if (out.size >= limit) break
                    collectVideoRenderers(value, out, seen, limit)
                }
            }
            is JsonArray -> {
                for (item in elem) {
                    if (out.size >= limit) break
                    collectVideoRenderers(item, out, seen, limit)
                }
            }
            is JsonPrimitive -> Unit
        }
    }

    private fun extractText(elem: JsonElement?): String {
        val obj = elem as? JsonObject ?: return ""
        obj["simpleText"]?.jsonPrimitive?.contentOrNull?.let { return it }
        val runs = obj["runs"] as? JsonArray ?: return ""
        return runs.mapNotNull { (it as? JsonObject)?.get("text")?.jsonPrimitive?.contentOrNull }
            .joinToString("")
    }

    companion object {
        private val JSON_MEDIA_TYPE = "application/json; charset=utf-8".toMediaType()
        private const val WEB_USER_AGENT =
            "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Mobile Safari/537.36"
    }
}
