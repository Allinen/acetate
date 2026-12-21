package io.github.allinen.acetate

import android.content.Context
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.media3.common.PlaybackParameters
import androidx.media3.exoplayer.ExoPlayer
import uniffi.acetate_ffi.Playback
import kotlin.math.abs
import kotlin.math.roundToInt

/**
 * Playback speed (0.5x to 2.0x) with optional pitch correction.
 *
 * When [preservePitch] is true, ExoPlayer keeps pitch unchanged while changing tempo.
 * When false, pitch shifts proportionally with speed (tape / vinyl style).
 */
object PlaybackSpeed {
    const val MIN_SPEED = 0.5f
    const val MAX_SPEED = 2.0f
    const val DEFAULT_SPEED = 1.0f
    val PRESETS = listOf(0.5f, 0.75f, 0.85f, 1.0f, 1.25f, 1.5f, 2.0f)

    private var prefs: android.content.SharedPreferences? = null
    private var player: ExoPlayer? = null
    private var playback: Playback? = null

    var speed by mutableFloatStateOf(DEFAULT_SPEED)
        private set
    var preservePitch by mutableStateOf(true)
        private set

    fun init(context: Context) {
        prefs = context.getSharedPreferences("playback_speed", Context.MODE_PRIVATE)
        speed = (prefs?.getFloat("speed", DEFAULT_SPEED) ?: DEFAULT_SPEED).coerceIn(MIN_SPEED, MAX_SPEED)
        preservePitch = prefs?.getBoolean("preserve_pitch", true) ?: true
    }

    fun chooseSpeed(value: Float) {
        speed = ((value.coerceIn(MIN_SPEED, MAX_SPEED) * 20f).roundToInt() / 20f)
        prefs?.edit()?.putFloat("speed", speed)?.apply()
        playback?.setSpeed(speed)
        apply()
    }

    fun choosePreservePitch(enabled: Boolean) {
        preservePitch = enabled
        prefs?.edit()?.putBoolean("preserve_pitch", preservePitch)?.apply()
        apply()
    }

    fun reset() = chooseSpeed(DEFAULT_SPEED)

    /** The core playback controller; kept in sync so position interpolation matches [speed]. */
    fun attachCore(playback: Playback) {
        this.playback = playback
        playback.setSpeed(speed)
    }

    /** The service's player (null: it's gone). Must be called on the main thread. */
    fun attach(player: ExoPlayer?) {
        this.player = player
        apply()
    }

    fun format(value: Float): String {
        val rounded = (value * 100f).roundToInt() / 100f
        return when {
            abs(rounded - rounded.roundToInt()) < 0.005f -> "%.0f×".format(rounded)
            abs(rounded * 10f - (rounded * 10f).roundToInt()) < 0.05f -> "%.1f×".format(rounded)
            else -> "%.2f×".format(rounded)
        }
    }

    private fun apply() {
        val pitch = if (preservePitch) 1.0f else speed
        player?.playbackParameters = PlaybackParameters(speed, pitch)
    }
}
