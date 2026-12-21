package io.github.allinen.acetate

import android.content.Context
import android.media.AudioDeviceInfo
import android.media.AudioManager
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.setValue
import kotlin.math.roundToLong

/**
 * How far to move the lyrics from the player's position, in milliseconds (positive:
 * sooner). What the player says it has played isn't quite what's heard: a Bluetooth
 * headset adds a delay the phone knows only roughly, so there's one setting for when one
 * is connected and one for everything else.
 */
object LyricsTiming {
    const val DEFAULT_LEAD_IN_MS = 1500
    const val MAX_LEAD_IN_MS = 5000

    private var prefs: android.content.SharedPreferences? = null
    private var audio: AudioManager? = null

    var bluetoothMs by mutableIntStateOf(0)
        private set
    var otherMs by mutableIntStateOf(0)
        private set
    /** Lead-in when jumping just before a line in the lyrics sync screen, in playback ms. */
    var leadInMs by mutableIntStateOf(DEFAULT_LEAD_IN_MS)
        private set

    fun init(context: Context) {
        prefs = context.getSharedPreferences("lyrics", Context.MODE_PRIVATE)
        audio = context.getSystemService(AudioManager::class.java)
        bluetoothMs = prefs?.getInt("bluetooth_ms", 0) ?: 0
        otherMs = prefs?.getInt("other_ms", 0) ?: 0
        leadInMs = (prefs?.getInt("lead_in_ms", DEFAULT_LEAD_IN_MS) ?: DEFAULT_LEAD_IN_MS).coerceIn(0, MAX_LEAD_IN_MS)
    }

    fun setBluetooth(ms: Int) {
        bluetoothMs = ms
        prefs?.edit()?.putInt("bluetooth_ms", ms)?.apply()
    }

    fun setOther(ms: Int) {
        otherMs = ms
        prefs?.edit()?.putInt("other_ms", ms)?.apply()
    }

    fun setLeadIn(ms: Int) {
        leadInMs = ms.coerceIn(0, MAX_LEAD_IN_MS)
        prefs?.edit()?.putInt("lead_in_ms", leadInMs)?.apply()
    }

    /** Whether a Bluetooth headset or speaker is connected for music. */
    fun bluetoothConnected(): Boolean =
        audio?.getDevices(AudioManager.GET_DEVICES_OUTPUTS)?.any {
            it.type == AudioDeviceInfo.TYPE_BLUETOOTH_A2DP || it.type == AudioDeviceInfo.TYPE_BLE_HEADSET ||
                it.type == AudioDeviceInfo.TYPE_BLE_SPEAKER
        } == true

    /** The offset for the way it's listened to now. */
    fun offsetMs(): Int = if (bluetoothConnected()) bluetoothMs else otherMs

    /** The offset converted from real-time milliseconds into track milliseconds at [speed]. */
    fun offsetMsAtSpeed(speed: Float): Long {
        val rate = if (speed.isFinite() && speed > 0f) speed.toDouble() else 1.0
        return (offsetMs() * rate).roundToLong()
    }

    /** The sync lead-in converted from playback milliseconds into track milliseconds at [speed]. */
    fun leadInTrackMs(speed: Float): Long {
        val rate = if (speed.isFinite() && speed > 0f) speed.toDouble() else 1.0
        return (leadInMs * rate).roundToLong().coerceAtLeast(0L)
    }
}
