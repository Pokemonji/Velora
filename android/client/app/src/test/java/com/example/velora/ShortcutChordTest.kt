package com.example.velora

import java.nio.ByteBuffer
import org.junit.Assert.assertEquals
import org.junit.Test

class ShortcutChordTest {
    @Test
    fun chordReleasesKeysInReverseOrder() {
        val input = RemoteDesktopInput()
        input.configure(true)
        input.poll(0) // the initial release-all record
        input.tapChord(intArrayOf(0xa2, 0xa0, 0x1b))
        val events = generateSequence { input.poll(0) }.map {
            val record = ByteBuffer.wrap(it)
            record.getInt(8) to record.getInt(12)
        }.toList()
        assertEquals(listOf(0xa2 to 1, 0xa0 to 1, 0x1b to 1, 0x1b to 0, 0xa0 to 0, 0xa2 to 0), events)
    }
}
