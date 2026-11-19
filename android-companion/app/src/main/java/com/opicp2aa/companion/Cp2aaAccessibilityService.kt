package com.opicp2aa.companion

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.GestureDescription
import android.graphics.Path
import android.graphics.PointF
import android.os.Build
import android.util.DisplayMetrics
import android.view.WindowManager
import android.view.accessibility.AccessibilityEvent
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlin.math.hypot

/**
 * AccessibilityService providing MG3 head-unit touch-back (`dispatchGesture`) during Mode 2
 * Screen Mirror + OLED Blackout.
 */
class Cp2aaAccessibilityService : AccessibilityService() {

    private data class TouchSample(val x: Float, val y: Float, val timeMs: Long)

    private val activeStroke = ArrayList<TouchSample>(64)
    private var strokeStartMs = 0L

    override fun onServiceConnected() {
        super.onServiceConnected()
        instance = this
        _isEnabled.value = true
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) {
        // Passive listener; only dispatchGesture touch-back is used.
    }

    override fun onInterrupt() {
        synchronized(activeStroke) {
            activeStroke.clear()
        }
    }

    override fun onDestroy() {
        if (instance === this) {
            instance = null
        }
        _isEnabled.value = false
        super.onDestroy()
    }

    fun dispatchNormalizedTouch(action: String, normX: Float, normY: Float) {
        val pt = toScreenPixels(normX, normY)
        val now = System.currentTimeMillis()
        when (action) {
            "down" -> {
                synchronized(activeStroke) {
                    activeStroke.clear()
                    strokeStartMs = now
                    activeStroke.add(TouchSample(pt.x, pt.y, now))
                }
            }
            "move" -> {
                synchronized(activeStroke) {
                    if (activeStroke.isEmpty()) {
                        strokeStartMs = now
                        activeStroke.add(TouchSample(pt.x, pt.y, now))
                    } else {
                        val last = activeStroke.last()
                        if (hypot((pt.x - last.x).toDouble(), (pt.y - last.y).toDouble()) >= 4.0) {
                            activeStroke.add(TouchSample(pt.x, pt.y, now))
                        }
                    }
                    Unit
                }
            }
            "up" -> {
                val samples: List<TouchSample>
                val startMs: Long
                synchronized(activeStroke) {
                    if (activeStroke.isEmpty()) {
                        activeStroke.add(TouchSample(pt.x, pt.y, now))
                        strokeStartMs = now
                    } else {
                        activeStroke.add(TouchSample(pt.x, pt.y, now))
                    }
                    samples = activeStroke.toList()
                    startMs = strokeStartMs
                    activeStroke.clear()
                }
                emitGestureFromSamples(samples, now - startMs)
            }
        }
    }

    private fun emitGestureFromSamples(samples: List<TouchSample>, rawDurationMs: Long) {
        if (samples.isEmpty()) return
        val first = samples.first()
        val last = samples.last()
        val distance = hypot((last.x - first.x).toDouble(), (last.y - first.y).toDouble())

        val path = Path().apply {
            moveTo(first.x, first.y)
            if (distance < 18.0 || samples.size == 1) {
                lineTo(first.x + 0.5f, first.y + 0.5f)
            } else {
                for (i in 1 until samples.size) {
                    lineTo(samples[i].x, samples[i].y)
                }
            }
        }

        val durationMs = if (distance < 18.0) {
            45L
        } else {
            rawDurationMs.coerceIn(70L, 450L)
        }

        val stroke = GestureDescription.StrokeDescription(path, 0L, durationMs)
        val gesture = GestureDescription.Builder().addStroke(stroke).build()
        dispatchGesture(gesture, null, null)
    }

    @Suppress("DEPRECATION")
    private fun toScreenPixels(normX: Float, normY: Float): PointF {
        val wm = getSystemService(WINDOW_SERVICE) as WindowManager
        val width: Int
        val height: Int
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val bounds = wm.maximumWindowMetrics.bounds
            width = bounds.width()
            height = bounds.height()
        } else {
            val dm = DisplayMetrics()
            wm.defaultDisplay.getRealMetrics(dm)
            width = dm.widthPixels
            height = dm.heightPixels
        }
        val x = (normX.coerceIn(0f, 1f) * (width - 1).coerceAtLeast(1)).coerceIn(1f, (width - 1).toFloat())
        val y = (normY.coerceIn(0f, 1f) * (height - 1).coerceAtLeast(1)).coerceIn(1f, (height - 1).toFloat())
        return PointF(x, y)
    }

    companion object {
        @Volatile
        private var instance: Cp2aaAccessibilityService? = null

        private val _isEnabled = MutableStateFlow(false)
        val isEnabled: StateFlow<Boolean> = _isEnabled.asStateFlow()

        fun dispatchRemoteTouch(action: String, normX: Float, normY: Float): Boolean {
            val svc = instance ?: return false
            svc.dispatchNormalizedTouch(action, normX, normY)
            return true
        }
    }
}
