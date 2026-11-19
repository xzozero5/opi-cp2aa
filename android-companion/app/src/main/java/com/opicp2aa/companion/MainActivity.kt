package com.opicp2aa.companion

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.view.View
import android.view.inputmethod.EditorInfo
import android.widget.LinearLayout
import android.widget.SeekBar
import android.widget.TextView
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import com.opicp2aa.companion.databinding.ActivityMainBinding
import kotlinx.coroutines.launch

/**
 * Sleek matte-obsidian (`#0E1015`) companion dashboard matching the OPi-CP2AA OEM theme.
 * Supports YouTube Share intents (`ACTION_SEND`), Screen-Off YouTube Cast (Mode 1),
 * Screen Mirror + `#000000` AMOLED Blackout (Mode 2), Dual-Network live routing status,
 * and Accessibility Touch-Back setup.
 */
class MainActivity : AppCompatActivity() {

    private lateinit var binding: ActivityMainBinding
    private var userScrubbing = false
    private var pendingMirrorLaunchAfterAudioPerm = false

    private val notificationPermLauncher = registerForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) { _ -> }

    private val recordAudioPermLauncher = registerForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) { _ ->
        if (pendingMirrorLaunchAfterAudioPerm) {
            pendingMirrorLaunchAfterAudioPerm = false
            launchMediaProjectionPicker()
        }
    }

    private val mediaProjectionLauncher = registerForActivityResult(
        ActivityResultContracts.StartActivityForResult()
    ) { result ->
        if (result.resultCode == Activity.RESULT_OK && result.data != null) {
            CastForegroundService.startAction(this, CastForegroundService.ACTION_START_MIRROR) {
                putExtra(CastForegroundService.EXTRA_PROJECTION_RESULT_CODE, result.resultCode)
                putExtra(CastForegroundService.EXTRA_PROJECTION_DATA, result.data)
            }
            if (binding.swAutoBlackout.isChecked) {
                startActivity(Intent(this, BlackoutActivity::class.java))
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        binding = ActivityMainBinding.inflate(layoutInflater)
        setContentView(binding.root)

        requestNotificationPermissionIfNeeded()
        CastForegroundService.startAction(this, CastForegroundService.ACTION_CONNECT_ONLY)

        wireControls()
        observeStates()
        handleIncomingIntent(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleIncomingIntent(intent)
    }

    private fun wireControls() {
        binding.swHd720p.setOnCheckedChangeListener { _, isChecked ->
            CastForegroundService.startAction(this, CastForegroundService.ACTION_SET_QUALITY) {
                putExtra(CastForegroundService.EXTRA_HD_720P, isChecked)
            }
        }

        binding.etYoutubeInput.setOnEditorActionListener { _, actionId, _ ->
            if (actionId == EditorInfo.IME_ACTION_GO) {
                triggerSmartCast()
                true
            } else {
                false
            }
        }

        binding.btnCastYoutube.setOnClickListener { triggerSmartCast() }

        binding.btnSearchYoutube.setOnClickListener {
            val query = binding.etYoutubeInput.text?.toString()?.trim().orEmpty()
            if (query.isNotEmpty()) {
                CastForegroundService.startAction(this, CastForegroundService.ACTION_SEARCH_QUERY) {
                    putExtra(CastForegroundService.EXTRA_INPUT, query)
                }
            }
        }

        binding.btnPlayPause.setOnClickListener {
            CastForegroundService.startAction(this, CastForegroundService.ACTION_PLAY_PAUSE)
        }
        binding.btnSeekBack.setOnClickListener {
            CastForegroundService.startAction(this, CastForegroundService.ACTION_SEEK_REL) {
                putExtra(CastForegroundService.EXTRA_SEEK_DELTA_MS, -10_000L)
            }
        }
        binding.btnSeekFwd.setOnClickListener {
            CastForegroundService.startAction(this, CastForegroundService.ACTION_SEEK_REL) {
                putExtra(CastForegroundService.EXTRA_SEEK_DELTA_MS, 10_000L)
            }
        }

        binding.seekPlayback.setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
            override fun onProgressChanged(seekBar: SeekBar?, progress: Int, fromUser: Boolean) = Unit
            override fun onStartTrackingTouch(seekBar: SeekBar?) {
                userScrubbing = true
            }

            override fun onStopTrackingTouch(seekBar: SeekBar?) {
                userScrubbing = false
                val dur = CastForegroundService.serviceState.value.currentMeta.durationMs
                if (dur > 0 && seekBar != null) {
                    val targetMs = (dur * seekBar.progress) / 1000L
                    CastForegroundService.startAction(
                        this@MainActivity,
                        CastForegroundService.ACTION_SEEK_TO
                    ) {
                        putExtra(CastForegroundService.EXTRA_SEEK_POS_MS, targetMs)
                    }
                }
            }
        })

        binding.btnStartMirror.setOnClickListener {
            val hasRecordAudio = ContextCompat.checkSelfPermission(
                this,
                Manifest.permission.RECORD_AUDIO
            ) == PackageManager.PERMISSION_GRANTED
            if (!hasRecordAudio) {
                pendingMirrorLaunchAfterAudioPerm = true
                recordAudioPermLauncher.launch(Manifest.permission.RECORD_AUDIO)
            } else {
                launchMediaProjectionPicker()
            }
        }

        binding.btnOpenBlackout.setOnClickListener {
            startActivity(Intent(this, BlackoutActivity::class.java))
        }

        binding.btnAccessibilitySettings.setOnClickListener {
            startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS))
        }

        binding.btnStopCast.setOnClickListener {
            CastForegroundService.startAction(this, CastForegroundService.ACTION_STOP)
        }
    }

    private fun observeStates() {
        lifecycleScope.launch {
            repeatOnLifecycle(Lifecycle.State.STARTED) {
                launch {
                    CastForegroundService.serviceState.collect { st ->
                        renderServiceState(st)
                    }
                }
                launch {
                    Cp2aaAccessibilityService.isEnabled.collect { enabled ->
                        binding.tvAccessibilityStatus.text = if (enabled) {
                            "Active — MG3 head-unit touch controls phone screen"
                        } else {
                            "Disabled — tap Settings to enable Touch-Back"
                        }
                        binding.tvAccessibilityStatus.setTextColor(
                            ContextCompat.getColor(
                                this@MainActivity,
                                if (enabled) R.color.status_ok else R.color.status_warn
                            )
                        )
                    }
                }
            }
        }
    }

    private fun renderServiceState(st: CompanionUiState) {
        binding.tvStatusSubtitle.text = st.statusMessage

        binding.tvBoardPill.text = if (st.boardConnected) ":5290 Live" else ":5290 Wait"
        binding.tvBoardPill.setTextColor(
            ContextCompat.getColor(
                this,
                if (st.boardConnected) R.color.status_ok else R.color.status_warn
            )
        )

        binding.tvWifiRoute.text = "Board AP: ${st.networkState.boardRouteLabel}"
        binding.tvCellularRoute.text = "Internet: ${st.networkState.internetRouteLabel}"

        val isYoutube = st.activeMode == CastMode.YOUTUBE
        binding.layoutNowPlaying.visibility = if (isYoutube) View.VISIBLE else View.GONE
        if (isYoutube) {
            val meta = st.currentMeta
            binding.tvNowPlayingTitle.text = meta.title.ifBlank { "YouTube Video" }
            val timeStr = "${formatTime(meta.positionMs)} / ${formatTime(meta.durationMs)}"
            binding.tvNowPlayingMeta.text = "${meta.channel} • $timeStr"
            binding.btnPlayPause.text = if (meta.playing) "Pause" else "Play"
            if (!userScrubbing && meta.durationMs > 0L) {
                val pct = ((meta.positionMs * 1000L) / meta.durationMs).toInt().coerceIn(0, 1000)
                binding.seekPlayback.progress = pct
            }
        }

        binding.btnOpenBlackout.isEnabled = st.activeMode == CastMode.MIRROR
        binding.btnStopCast.isEnabled = st.activeMode != CastMode.IDLE || st.resolving

        if (!st.lastError.isNullOrBlank()) {
            binding.tvErrorBanner.visibility = View.VISIBLE
            binding.tvErrorBanner.text = st.lastError
        } else {
            binding.tvErrorBanner.visibility = View.GONE
        }

        renderSearchResults(st.searchResults)
    }

    private fun renderSearchResults(results: List<CastSearchResult>) {
        val container = binding.layoutSearchResults
        container.removeAllViews()
        if (results.isEmpty()) {
            container.visibility = View.GONE
            return
        }
        container.visibility = View.VISIBLE
        val padH = (12 * resources.displayMetrics.density).toInt()
        val padV = (10 * resources.displayMetrics.density).toInt()
        val marginB = (8 * resources.displayMetrics.density).toInt()

        for (item in results.take(8)) {
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                setBackgroundResource(R.drawable.bg_input)
                setPadding(padH, padV, padH, padV)
                val lp = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT
                )
                lp.bottomMargin = marginB
                layoutParams = lp
                isClickable = true
                isFocusable = true
                setOnClickListener {
                    val url = "https://www.youtube.com/watch?v=${item.videoId}"
                    binding.etYoutubeInput.setText(url)
                    CastForegroundService.startAction(
                        this@MainActivity,
                        CastForegroundService.ACTION_PLAY_INPUT
                    ) {
                        putExtra(CastForegroundService.EXTRA_INPUT, url)
                    }
                }
            }

            val titleTv = TextView(this).apply {
                text = item.title
                setTextColor(ContextCompat.getColor(this@MainActivity, R.color.text_primary))
                textSize = 13f
                maxLines = 2
            }
            val subTv = TextView(this).apply {
                val durSuffix = if (item.duration.isNotBlank()) " • ${item.duration}" else ""
                text = "${item.channel}$durSuffix"
                setTextColor(ContextCompat.getColor(this@MainActivity, R.color.text_secondary))
                textSize = 11.5f
            }
            row.addView(titleTv)
            row.addView(subTv)
            container.addView(row)
        }
    }

    private fun triggerSmartCast() {
        val raw = binding.etYoutubeInput.text?.toString()?.trim().orEmpty()
        if (raw.isEmpty()) return
        when (YoutubeUrlParser.parse(raw)) {
            is ParsedMediaInput.SearchQuery -> {
                CastForegroundService.startAction(this, CastForegroundService.ACTION_SEARCH_QUERY) {
                    putExtra(CastForegroundService.EXTRA_INPUT, raw)
                }
            }
            is ParsedMediaInput.YouTubeVideo,
            is ParsedMediaInput.DirectStream -> {
                CastForegroundService.startAction(this, CastForegroundService.ACTION_PLAY_INPUT) {
                    putExtra(CastForegroundService.EXTRA_INPUT, raw)
                }
            }
        }
    }

    private fun launchMediaProjectionPicker() {
        val mpm = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        mediaProjectionLauncher.launch(mpm.createScreenCaptureIntent())
    }

    private fun handleIncomingIntent(intent: Intent?) {
        if (intent?.action == Intent.ACTION_SEND && intent.type == "text/plain") {
            val sharedText = intent.getStringExtra(Intent.EXTRA_TEXT)?.trim().orEmpty()
            if (sharedText.isNotEmpty()) {
                binding.etYoutubeInput.setText(sharedText)
                CastForegroundService.startAction(this, CastForegroundService.ACTION_PLAY_INPUT) {
                    putExtra(CastForegroundService.EXTRA_INPUT, sharedText)
                }
            }
        }
    }

    private fun requestNotificationPermissionIfNeeded() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            val granted = ContextCompat.checkSelfPermission(
                this,
                Manifest.permission.POST_NOTIFICATIONS
            ) == PackageManager.PERMISSION_GRANTED
            if (!granted) {
                notificationPermLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
            }
        }
    }

    private fun formatTime(ms: Long): String {
        val totalSec = (ms / 1000L).coerceAtLeast(0L)
        val h = totalSec / 3600L
        val m = (totalSec % 3600L) / 60L
        val s = totalSec % 60L
        return if (h > 0) {
            String.format("%d:%02d:%02d", h, m, s)
        } else {
            String.format("%02d:%02d", m, s)
        }
    }
}
