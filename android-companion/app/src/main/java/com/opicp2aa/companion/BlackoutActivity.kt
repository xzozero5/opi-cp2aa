package com.opicp2aa.companion

import android.graphics.Color
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.GestureDetector
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.TextView
import androidx.appcompat.app.AppCompatActivity
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.launch

/**
 * Pure `#000000` AMOLED Blackout Curtain for Mode 2 Screen Mirror.
 *
 * Keeps the screen logically awake so Android keeps rendering mirrored apps while turning AMOLED
 * pixels completely off (`#000000`) and dimming hardware brightness to minimum. Double-tap or
 * long-press anywhere exits back to the phone UI.
 */
class BlackoutActivity : AppCompatActivity() {
    private val handler = Handler(Looper.getMainLooper())
    private lateinit var hintView: TextView

    private val dimHintRunnable = Runnable {
        if (::hintView.isInitialized) {
            hintView.animate().alpha(0.08f).setDuration(800L).start()
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        WindowCompat.setDecorFitsSystemWindows(window, false)
        window.statusBarColor = Color.BLACK
        window.navigationBarColor = Color.BLACK
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        window.attributes = window.attributes.apply {
            screenBrightness = 0.01f
        }

        val insetsController = WindowInsetsControllerCompat(window, window.decorView)
        insetsController.systemBarsBehavior =
            WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        insetsController.hide(WindowInsetsCompat.Type.systemBars())

        val root = FrameLayout(this).apply {
            setBackgroundColor(Color.BLACK)
            isClickable = true
            isFocusable = true
        }

        hintView = TextView(this).apply {
            text = "OLED Blackout Active\nDouble-tap or long-press to exit"
            setTextColor(0xFF94A3B8.toInt())
            textSize = 13f
            gravity = Gravity.CENTER
            alpha = 0.45f
            setPadding(48, 32, 48, 32)
        }

        val lp = FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.WRAP_CONTENT,
            FrameLayout.LayoutParams.WRAP_CONTENT,
            Gravity.CENTER
        )
        root.addView(hintView, lp)

        val detector = GestureDetector(
            this,
            object : GestureDetector.SimpleOnGestureListener() {
                override fun onDown(e: MotionEvent): Boolean = true

                override fun onSingleTapConfirmed(e: MotionEvent): Boolean {
                    hintView.animate().cancel()
                    hintView.alpha = 0.45f
                    handler.removeCallbacks(dimHintRunnable)
                    handler.postDelayed(dimHintRunnable, 2500L)
                    return true
                }

                override fun onDoubleTap(e: MotionEvent): Boolean {
                    finish()
                    return true
                }

                override fun onLongPress(e: MotionEvent) {
                    finish()
                }
            }
        )

        root.setOnTouchListener { _: View, event: MotionEvent ->
            detector.onTouchEvent(event)
            true
        }

        setContentView(root)
        handler.postDelayed(dimHintRunnable, 3000L)

        // Automatically exit blackout if cast stops from the car head unit
        lifecycleScope.launch {
            repeatOnLifecycle(Lifecycle.State.STARTED) {
                CastForegroundService.serviceState.collect { st ->
                    if (st.activeMode != CastMode.MIRROR) {
                        finish()
                    }
                }
            }
        }
    }

    override fun onDestroy() {
        handler.removeCallbacks(dimHintRunnable)
        super.onDestroy()
    }
}
