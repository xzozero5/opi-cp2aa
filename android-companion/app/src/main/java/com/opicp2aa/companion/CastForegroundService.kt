package com.opicp2aa.companion

import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.media.projection.MediaProjectionManager
import android.media.session.MediaSession
import android.media.session.PlaybackState
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import java.io.BufferedInputStream
import java.io.BufferedOutputStream
import java.net.Socket
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

enum class CastMode {
    IDLE,
    YOUTUBE,
    MIRROR
}

data class CompanionUiState(
    val activeMode: CastMode = CastMode.IDLE,
    val boardConnected: Boolean = false,
    val networkState: DualNetworkState = DualNetworkState(),
    val statusMessage: String = "Ready — connect to OPi-CP2AA Wi-Fi",
    val currentMeta: CastMeta = CastMeta(mode = "youtube", playing = false),
    val searchResults: List<CastSearchResult> = emptyList(),
    val preferredHeight: Int = 480,
    val preferredWidth: Int = 800,
    val preferredFps: Int = 30,
    val resolving: Boolean = false,
    val lastError: String? = null
)

/**
 * Foreground service hosting Dual-Network TCP `:5290` transport, Mode 1 Screen-Off YouTube Cast,
 * Mode 2 Screen Mirror + AudioPlaybackCapture, Partial WakeLock + Low-Latency WifiLock,
 * MediaSession keys, and remote `0x10` control dispatch.
 */
class CastForegroundService : Service() {

    private val serviceScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)

    private lateinit var dualNetwork: DualNetworkManager
    private lateinit var youtubeResolver: YoutubeStreamResolver
    private var exoPipeline: ExoPlayerCastPipeline? = null
    private var mirrorPipeline: MirrorCastPipeline? = null

    private var wakeLock: PowerManager.WakeLock? = null
    private var wifiLock: WifiManager.WifiLock? = null
    private var mediaSession: MediaSession? = null

    private data class QueuedFrame(
        val kind: Int,
        val flags: Int,
        val ptsUs: Long,
        val payload: ByteArray
    )

    private val txQueue = LinkedBlockingQueue<QueuedFrame>(120)
    private val transportRunning = AtomicBoolean(false)
    private var transportThread: Thread? = null

    @Volatile
    private var activeSocket: Socket? = null

    @Volatile
    private var latestCodecConfig: ByteArray? = null

    @Volatile
    private var latestMeta: CastMeta = CastMeta(mode = "youtube", playing = false)

    override fun onCreate() {
        super.onCreate()
        createNotificationChannel()
        dualNetwork = DualNetworkManager(this).also { it.start() }
        youtubeResolver = YoutubeStreamResolver(this, dualNetwork)

        serviceScope.launch {
            dualNetwork.state.collect { net ->
                updateState {
                    it.copy(
                        networkState = net,
                        boardConnected = net.boardConnected
                    )
                }
            }
        }

        setupMediaSession()
        startBoardTransport()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val action = intent?.action

        if (action == ACTION_START_MIRROR) {
            val resultCode = intent.getIntExtra(EXTRA_PROJECTION_RESULT_CODE, Activity.RESULT_CANCELED)
            val resultData: Intent? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                intent.getParcelableExtra(EXTRA_PROJECTION_DATA, Intent::class.java)
            } else {
                @Suppress("DEPRECATION")
                intent.getParcelableExtra(EXTRA_PROJECTION_DATA)
            }
            if (resultCode == Activity.RESULT_OK && resultData != null) {
                promoteForeground(
                    mode = CastMode.MIRROR,
                    subtitle = "Screen Mirror + OLED Blackout active",
                    includeMediaProjection = true
                )
                startMirrorInternal(resultCode, resultData)
            } else {
                updateState { it.copy(lastError = "Screen capture permission cancelled") }
            }
            return START_NOT_STICKY
        }

        promoteForeground(
            mode = _serviceState.value.activeMode,
            subtitle = _serviceState.value.statusMessage,
            includeMediaProjection = false
        )

        when (action) {
            ACTION_STOP -> stopActiveCast(disconnectTransport = false)
            ACTION_SHUTDOWN -> {
                stopActiveCast(disconnectTransport = true)
                stopSelf()
            }
            ACTION_PLAY_INPUT -> {
                val input = intent.getStringExtra(EXTRA_INPUT).orEmpty()
                if (input.isNotBlank()) {
                    handlePlayOrSearchInput(input, autoPlaySearch = true)
                }
            }
            ACTION_SEARCH_QUERY -> {
                val query = intent.getStringExtra(EXTRA_INPUT).orEmpty()
                if (query.isNotBlank()) {
                    performSearch(query)
                }
            }
            ACTION_PLAY_PAUSE -> handlePlaybackCommand(ControlCommand.PlayPause)
            ACTION_SEEK_REL -> {
                val delta = intent.getLongExtra(EXTRA_SEEK_DELTA_MS, 0L)
                handlePlaybackCommand(ControlCommand.SeekRel(delta))
            }
            ACTION_SEEK_TO -> {
                val pos = intent.getLongExtra(EXTRA_SEEK_POS_MS, 0L)
                handlePlaybackCommand(ControlCommand.SeekTo(pos))
            }
            ACTION_SET_QUALITY -> {
                val is720 = intent.getBooleanExtra(EXTRA_HD_720P, false)
                updateState {
                    it.copy(
                        preferredWidth = if (is720) 1280 else 800,
                        preferredHeight = if (is720) 720 else 480
                    )
                }
            }
            ACTION_CONNECT_ONLY -> {
                startBoardTransport()
            }
        }
        return START_STICKY
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onDestroy() {
        stopActiveCast(disconnectTransport = true)
        dualNetwork.stop()
        mediaSession?.release()
        mediaSession = null
        serviceScope.cancel()
        super.onDestroy()
    }

    private fun promoteForeground(
        mode: CastMode,
        subtitle: String,
        includeMediaProjection: Boolean
    ) {
        val notif = buildNotification(mode, subtitle)
        val fgsType = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            if (includeMediaProjection) {
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK or
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
            } else {
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK
            }
        } else {
            0
        }
        ServiceCompat.startForeground(this, NOTIF_ID, notif, fgsType)
    }

    private fun handlePlayOrSearchInput(rawInput: String, autoPlaySearch: Boolean) {
        val parsed = YoutubeUrlParser.parse(rawInput)
        if (parsed is ParsedMediaInput.SearchQuery && !autoPlaySearch) {
            performSearch(parsed.query)
            return
        }

        acquireLocks()
        startBoardTransport()
        updateState {
            it.copy(
                resolving = true,
                lastError = null,
                statusMessage = "Resolving stream..."
            )
        }

        serviceScope.launch {
            try {
                val st = _serviceState.value
                val stream = if (parsed is ParsedMediaInput.SearchQuery) {
                    val results = youtubeResolver.search(parsed.query)
                    updateState { it.copy(searchResults = results) }
                    sendMetaUpdate(latestMeta.copy(results = results))
                    val first = results.firstOrNull()
                        ?: throw IllegalStateException("No search results for '${parsed.query}'")
                    youtubeResolver.resolveVideo(first.videoId, st.preferredHeight)
                } else {
                    youtubeResolver.resolveInput(rawInput, st.preferredHeight)
                }

                startYoutubePipeline(stream)
            } catch (e: Exception) {
                updateState {
                    it.copy(
                        resolving = false,
                        lastError = e.message ?: "Failed to resolve media",
                        statusMessage = "Stream error: ${e.message ?: "unknown"}"
                    )
                }
            }
        }
    }

    private fun performSearch(query: String) {
        startBoardTransport()
        updateState {
            it.copy(
                resolving = true,
                lastError = null,
                statusMessage = "Searching YouTube for \"$query\"..."
            )
        }
        serviceScope.launch {
            try {
                val results = youtubeResolver.search(query)
                updateState {
                    it.copy(
                        resolving = false,
                        searchResults = results,
                        statusMessage = "Found ${results.size} YouTube results"
                    )
                }
                exoPipeline?.updateSearchResults(results)
                sendMetaUpdate(latestMeta.copy(results = results))
            } catch (e: Exception) {
                updateState {
                    it.copy(
                        resolving = false,
                        lastError = e.message ?: "Search failed",
                        statusMessage = "Search error"
                    )
                }
            }
        }
    }

    private fun startYoutubePipeline(stream: ResolvedStream) {
        mirrorPipeline?.stop()
        mirrorPipeline = null
        latestCodecConfig = null

        val pipeline = exoPipeline ?: ExoPlayerCastPipeline(
            context = this,
            httpClientProvider = { dualNetwork.httpClient() },
            onVideoFrame = { flags, ptsUs, annexB ->
                if (flags == CastProtocol.FLAG_CODEC_CONFIG) {
                    latestCodecConfig = annexB
                }
                enqueueFrame(CastProtocol.KIND_VIDEO, flags, ptsUs, annexB)
            },
            onAudioPcm = { ptsUs, pcm ->
                enqueueFrame(CastProtocol.KIND_AUDIO, 0, ptsUs, pcm)
            },
            onStateChanged = { meta ->
                sendMetaUpdate(meta)
                updateMediaSessionPlayback(meta)
                updateState {
                    it.copy(
                        activeMode = CastMode.YOUTUBE,
                        resolving = false,
                        currentMeta = meta,
                        statusMessage = if (meta.playing) {
                            "Casting (Screen-Off Ready): ${meta.title}"
                        } else {
                            "Paused: ${meta.title}"
                        }
                    )
                }
                updateNotification(CastMode.YOUTUBE, meta.title.ifBlank { "YouTube Cast" })
            },
            onError = { err ->
                updateState {
                    it.copy(
                        resolving = false,
                        lastError = err,
                        statusMessage = err
                    )
                }
            }
        ).also { exoPipeline = it }

        val st = _serviceState.value
        updateState {
            it.copy(
                activeMode = CastMode.YOUTUBE,
                resolving = false,
                lastError = null,
                statusMessage = "Starting: ${stream.title}"
            )
        }
        promoteForeground(CastMode.YOUTUBE, stream.title, includeMediaProjection = false)
        pipeline.start(
            stream = stream,
            width = st.preferredWidth,
            height = st.preferredHeight,
            fps = st.preferredFps,
            results = st.searchResults
        )
    }

    private fun startMirrorInternal(resultCode: Int, resultData: Intent) {
        exoPipeline?.stop()
        exoPipeline = null
        mirrorPipeline?.stop()
        mirrorPipeline = null
        latestCodecConfig = null
        acquireLocks()
        startBoardTransport()

        val mpm = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        val projection = try {
            mpm.getMediaProjection(resultCode, resultData)
        } catch (e: Exception) {
            updateState { it.copy(lastError = "MediaProjection error: ${e.message}") }
            return
        }

        val st = _serviceState.value
        val pipeline = MirrorCastPipeline(
            context = this,
            onVideoFrame = { flags, ptsUs, annexB ->
                if (flags == CastProtocol.FLAG_CODEC_CONFIG) {
                    latestCodecConfig = annexB
                }
                enqueueFrame(CastProtocol.KIND_VIDEO, flags, ptsUs, annexB)
            },
            onAudioPcm = { ptsUs, pcm ->
                enqueueFrame(CastProtocol.KIND_AUDIO, 0, ptsUs, pcm)
            },
            onStateChanged = { meta ->
                sendMetaUpdate(meta)
                updateState {
                    it.copy(
                        activeMode = CastMode.MIRROR,
                        currentMeta = meta,
                        lastError = null,
                        statusMessage = "Mirroring ${st.preferredWidth}x${st.preferredHeight}@${st.preferredFps}"
                    )
                }
            },
            onError = { err ->
                updateState { it.copy(lastError = err, statusMessage = err) }
            },
            onProjectionStopped = {
                serviceScope.launch {
                    stopActiveCast(disconnectTransport = false)
                }
            }
        )
        mirrorPipeline = pipeline
        pipeline.start(
            mediaProjection = projection,
            width = st.preferredWidth,
            height = st.preferredHeight,
            fps = st.preferredFps
        )
    }

    private fun stopActiveCast(disconnectTransport: Boolean) {
        exoPipeline?.stop()
        exoPipeline = null
        mirrorPipeline?.stop()
        mirrorPipeline = null
        latestCodecConfig = null
        txQueue.clear()

        val idleMeta = CastMeta(
            mode = "youtube",
            title = "",
            channel = "",
            playing = false,
            results = _serviceState.value.searchResults
        )
        sendMetaUpdate(idleMeta)
        updateMediaSessionPlayback(idleMeta)

        updateState {
            it.copy(
                activeMode = CastMode.IDLE,
                resolving = false,
                currentMeta = idleMeta,
                statusMessage = if (it.boardConnected) {
                    "Connected to OPi-CP2AA (:5290) — Ready"
                } else {
                    "Idle — Ready"
                }
            )
        }
        releaseLocks()
        promoteForeground(CastMode.IDLE, "Ready", includeMediaProjection = false)

        if (disconnectTransport) {
            stopBoardTransport()
        }
    }

    private fun handlePlaybackCommand(cmd: ControlCommand) {
        when (cmd) {
            ControlCommand.PlayPause -> {
                if (_serviceState.value.activeMode == CastMode.YOUTUBE) {
                    exoPipeline?.togglePlayPause()
                }
            }
            ControlCommand.Play -> exoPipeline?.play()
            ControlCommand.Pause -> exoPipeline?.pause()
            is ControlCommand.SeekRel -> exoPipeline?.seekRelative(cmd.deltaMs)
            is ControlCommand.SeekTo -> exoPipeline?.seekTo(cmd.positionMs)
            ControlCommand.Stop -> {
                serviceScope.launch { stopActiveCast(disconnectTransport = false) }
            }
            is ControlCommand.PlayUrl -> {
                if (cmd.url.isNotBlank()) {
                    handlePlayOrSearchInput(cmd.url, autoPlaySearch = true)
                }
            }
            is ControlCommand.Search -> {
                if (cmd.query.isNotBlank()) {
                    performSearch(cmd.query)
                }
            }
            is ControlCommand.Touch -> {
                when (_serviceState.value.activeMode) {
                    CastMode.YOUTUBE -> exoPipeline?.handleTouch(cmd.action, cmd.x, cmd.y)
                    CastMode.MIRROR -> Cp2aaAccessibilityService.dispatchRemoteTouch(
                        cmd.action,
                        cmd.x,
                        cmd.y
                    )
                    CastMode.IDLE -> Unit
                }
            }
            is ControlCommand.Unknown -> Unit
        }
    }

    private fun sendMetaUpdate(meta: CastMeta) {
        latestMeta = meta
        val payload = CastProtocol.encodeMetaPayload(meta)
        enqueueFrame(CastProtocol.KIND_META, 0, 0L, payload)
    }

    private fun enqueueFrame(kind: Int, flags: Int, ptsUs: Long, payload: ByteArray) {
        if (!dualNetwork.state.value.boardConnected && kind != CastProtocol.KIND_META) {
            return
        }
        if (payload.size > CastProtocol.MAX_PAYLOAD_LEN) return

        val frame = QueuedFrame(kind, flags, ptsUs, payload)
        if (txQueue.offer(frame)) return

        // Queue full: drop oldest disposable P-frame or audio chunk; keep META, SPS/PPS, and IDR
        val iterator = txQueue.iterator()
        while (iterator.hasNext()) {
            val queued = iterator.next()
            val disposable = (queued.kind == CastProtocol.KIND_AUDIO) ||
                (queued.kind == CastProtocol.KIND_VIDEO && queued.flags == 0)
            if (disposable) {
                iterator.remove()
                break
            }
        }
        txQueue.offer(frame)
    }

    private fun startBoardTransport() {
        if (transportRunning.getAndSet(true)) return
        val thread = Thread({ boardTransportLoop() }, "cp2aa-cast-tx")
        thread.isDaemon = true
        thread.start()
        transportThread = thread
    }

    private fun stopBoardTransport() {
        transportRunning.set(false)
        try {
            activeSocket?.close()
        } catch (_: Exception) {
        }
        activeSocket = null
        try {
            transportThread?.interrupt()
            transportThread?.join(500)
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
        }
        transportThread = null
        dualNetwork.setBoardConnected(false)
    }

    private fun boardTransportLoop() {
        while (transportRunning.get()) {
            var socket: Socket? = null
            var rxThread: Thread? = null
            try {
                socket = dualNetwork.openBoardSocket(
                    host = CastProtocol.DEFAULT_HOST,
                    port = CastProtocol.DEFAULT_PORT,
                    timeoutMs = 3500
                )
                activeSocket = socket
                dualNetwork.setBoardConnected(true)

                val out = BufferedOutputStream(socket.getOutputStream(), 65_536)
                val input = BufferedInputStream(socket.getInputStream(), 16_384)

                // Immediately push latest state + cached SPS/PPS and request fresh IDR
                CastProtocol.writeFrame(
                    out,
                    CastProtocol.KIND_META,
                    0,
                    0L,
                    CastProtocol.encodeMetaPayload(latestMeta)
                )
                latestCodecConfig?.let { csd ->
                    CastProtocol.writeFrame(
                        out,
                        CastProtocol.KIND_VIDEO,
                        CastProtocol.FLAG_CODEC_CONFIG,
                        0L,
                        csd
                    )
                }
                out.flush()
                exoPipeline?.requestKeyframe()
                mirrorPipeline?.requestKeyframe()

                rxThread = Thread({
                    try {
                        while (transportRunning.get() && !socket.isClosed) {
                            val frame = CastProtocol.readFrame(input) ?: break
                            if (frame.kind == CastProtocol.KIND_CONTROL && frame.payload.isNotEmpty()) {
                                val cmd = CastProtocol.parseControlCommand(frame.payload)
                                serviceScope.launch {
                                    handlePlaybackCommand(cmd)
                                }
                            }
                        }
                    } catch (_: Exception) {
                    } finally {
                        try {
                            socket.close()
                        } catch (_: Exception) {
                        }
                    }
                }, "cp2aa-cast-rx")
                rxThread.isDaemon = true
                rxThread.start()

                while (transportRunning.get() && !socket.isClosed) {
                    val item = txQueue.poll(2500L, TimeUnit.MILLISECONDS)
                    if (item != null) {
                        CastProtocol.writeFrame(out, item.kind, item.flags, item.ptsUs, item.payload)
                        // Drain queued frames immediately before flushing to minimize syscall overhead
                        var burst = 0
                        while (burst < 16) {
                            val next = txQueue.poll() ?: break
                            CastProtocol.writeFrame(out, next.kind, next.flags, next.ptsUs, next.payload)
                            burst++
                        }
                        out.flush()
                    } else {
                        CastProtocol.writeFrame(out, CastProtocol.KIND_KEEPALIVE)
                        out.flush()
                    }
                }
            } catch (_: Exception) {
                // Retry cleanly after short backoff
            } finally {
                dualNetwork.setBoardConnected(false)
                activeSocket = null
                try {
                    socket?.close()
                } catch (_: Exception) {
                }
                try {
                    rxThread?.join(300)
                } catch (_: InterruptedException) {
                    Thread.currentThread().interrupt()
                }
            }

            if (transportRunning.get()) {
                try {
                    Thread.sleep(1500L)
                } catch (_: InterruptedException) {
                    break
                }
            }
        }
    }

    private fun setupMediaSession() {
        mediaSession = MediaSession(this, "OPiCP2AACast").apply {
            setCallback(object : MediaSession.Callback() {
                override fun onPlay() = handlePlaybackCommand(ControlCommand.Play)
                override fun onPause() = handlePlaybackCommand(ControlCommand.Pause)
                override fun onFastForward() = handlePlaybackCommand(ControlCommand.SeekRel(10_000L))
                override fun onRewind() = handlePlaybackCommand(ControlCommand.SeekRel(-10_000L))
                override fun onSeekTo(pos: Long) = handlePlaybackCommand(ControlCommand.SeekTo(pos))
                override fun onStop() = handlePlaybackCommand(ControlCommand.Stop)
            })
            isActive = true
        }
    }

    private fun updateMediaSessionPlayback(meta: CastMeta) {
        val session = mediaSession ?: return
        val state = if (meta.playing) PlaybackState.STATE_PLAYING else PlaybackState.STATE_PAUSED
        val pb = PlaybackState.Builder()
            .setActions(
                PlaybackState.ACTION_PLAY or
                    PlaybackState.ACTION_PAUSE or
                    PlaybackState.ACTION_PLAY_PAUSE or
                    PlaybackState.ACTION_SEEK_TO or
                    PlaybackState.ACTION_FAST_FORWARD or
                    PlaybackState.ACTION_REWIND or
                    PlaybackState.ACTION_STOP
            )
            .setState(state, meta.positionMs, if (meta.playing) 1.0f else 0f)
            .build()
        session.setPlaybackState(pb)
    }

    private fun acquireLocks() {
        try {
            if (wakeLock == null) {
                val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
                wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "OPiCP2AA::CastWakeLock")
                    .apply { setReferenceCounted(false) }
            }
            if (wakeLock?.isHeld == false) {
                wakeLock?.acquire(4 * 60 * 60 * 1000L) // 4h safety ceiling
            }
        } catch (_: Exception) {
        }

        try {
            if (wifiLock == null) {
                val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
                @Suppress("DEPRECATION")
                val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    WifiManager.WIFI_MODE_FULL_LOW_LATENCY
                } else {
                    WifiManager.WIFI_MODE_FULL_HIGH_PERF
                }
                wifiLock = wm.createWifiLock(mode, "OPiCP2AA::CastWifiLock")
                    .apply { setReferenceCounted(false) }
            }
            if (wifiLock?.isHeld == false) {
                wifiLock?.acquire()
            }
        } catch (_: Exception) {
        }
    }

    private fun releaseLocks() {
        try {
            if (wakeLock?.isHeld == true) wakeLock?.release()
        } catch (_: Exception) {
        }
        try {
            if (wifiLock?.isHeld == true) wifiLock?.release()
        } catch (_: Exception) {
        }
    }

    private fun createNotificationChannel() {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        val channel = NotificationChannel(
            CHANNEL_ID,
            "OPi-CP2AA Cast Session",
            NotificationManager.IMPORTANCE_LOW
        ).apply {
            description = "Active wireless media and screen cast to OPi-CP2AA"
            setShowBadge(false)
        }
        nm.createNotificationChannel(channel)
    }

    private fun updateNotification(mode: CastMode, subtitle: String) {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        nm.notify(NOTIF_ID, buildNotification(mode, subtitle))
    }

    private fun buildNotification(mode: CastMode, subtitle: String): Notification {
        val openIntent = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java).apply {
                flags = Intent.FLAG_ACTIVITY_SINGLE_TOP
            },
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        val stopIntent = PendingIntent.getService(
            this,
            1,
            Intent(this, CastForegroundService::class.java).apply { action = ACTION_STOP },
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        val title = when (mode) {
            CastMode.YOUTUBE -> "OPi-CP2AA • Screen-Off Cast"
            CastMode.MIRROR -> "OPi-CP2AA • Screen Mirror"
            CastMode.IDLE -> "OPi-CP2AA Companion"
        }

        val builder = NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_cast_notification)
            .setContentTitle(title)
            .setContentText(subtitle)
            .setOngoing(mode != CastMode.IDLE)
            .setContentIntent(openIntent)
            .setOnlyAlertOnce(true)

        if (mode != CastMode.IDLE) {
            builder.addAction(0, "Stop Cast", stopIntent)
        }
        return builder.build()
    }

    private inline fun updateState(transform: (CompanionUiState) -> CompanionUiState) {
        _serviceState.value = transform(_serviceState.value)
    }

    companion object {
        private const val CHANNEL_ID = "cp2aa_cast"
        private const val NOTIF_ID = 5290

        const val ACTION_CONNECT_ONLY = "com.opicp2aa.companion.ACTION_CONNECT_ONLY"
        const val ACTION_PLAY_INPUT = "com.opicp2aa.companion.ACTION_PLAY_INPUT"
        const val ACTION_SEARCH_QUERY = "com.opicp2aa.companion.ACTION_SEARCH_QUERY"
        const val ACTION_START_MIRROR = "com.opicp2aa.companion.ACTION_START_MIRROR"
        const val ACTION_PLAY_PAUSE = "com.opicp2aa.companion.ACTION_PLAY_PAUSE"
        const val ACTION_SEEK_REL = "com.opicp2aa.companion.ACTION_SEEK_REL"
        const val ACTION_SEEK_TO = "com.opicp2aa.companion.ACTION_SEEK_TO"
        const val ACTION_SET_QUALITY = "com.opicp2aa.companion.ACTION_SET_QUALITY"
        const val ACTION_STOP = "com.opicp2aa.companion.ACTION_STOP"
        const val ACTION_SHUTDOWN = "com.opicp2aa.companion.ACTION_SHUTDOWN"

        const val EXTRA_INPUT = "extra_input"
        const val EXTRA_PROJECTION_RESULT_CODE = "extra_proj_code"
        const val EXTRA_PROJECTION_DATA = "extra_proj_data"
        const val EXTRA_SEEK_DELTA_MS = "extra_seek_delta_ms"
        const val EXTRA_SEEK_POS_MS = "extra_seek_pos_ms"
        const val EXTRA_HD_720P = "extra_hd_720p"

        private val _serviceState = MutableStateFlow(CompanionUiState())
        val serviceState: StateFlow<CompanionUiState> = _serviceState.asStateFlow()

        fun startAction(context: Context, action: String, extras: Intent.() -> Unit = {}) {
            val intent = Intent(context, CastForegroundService::class.java).apply {
                this.action = action
                extras()
            }
            context.startForegroundService(intent)
        }
    }
}
