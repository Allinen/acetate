package io.github.allinen.acetate

import android.content.Context
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import uniffi.acetate_ffi.ListEnd
import uniffi.acetate_ffi.ShuffleStyle

/**
 * Looping and shuffling, kept on this device: what happens at the end of a list, how
 * shuffle picks, and whether a shuffled list that starts over keeps its order.
 */
class PlayOrder(context: Context, private val model: Model) {
    private val prefs = context.getSharedPreferences("play_order", Context.MODE_PRIVATE)

    var listEnd by mutableStateOf(
        ListEnd.entries.find { it.name == prefs.getString("list_end", null) } ?: ListEnd.LOOP_UNLESS_SINGLE,
    )
        private set
    var shuffleStyle by mutableStateOf(
        ShuffleStyle.entries.find { it.name == prefs.getString("shuffle_style", null) } ?: ShuffleStyle.ROUNDS,
    )
        private set
    var sameOrderEachRound by mutableStateOf(prefs.getBoolean("same_order_each_round", false))
        private set

    init {
        apply()
    }

    fun chooseListEnd(end: ListEnd) {
        listEnd = end
        prefs.edit().putString("list_end", end.name).apply()
        apply()
    }

    fun chooseShuffleStyle(style: ShuffleStyle) {
        shuffleStyle = style
        prefs.edit().putString("shuffle_style", style.name).apply()
        apply()
    }

    fun chooseSameOrderEachRound(same: Boolean) {
        sameOrderEachRound = same
        prefs.edit().putBoolean("same_order_each_round", same).apply()
        apply()
    }

    private fun apply() {
        model.playback.setPlayOrder(listEnd, shuffleStyle, sameOrderEachRound)
    }
}
