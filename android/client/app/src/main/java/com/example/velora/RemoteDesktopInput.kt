package com.example.velora

import android.os.SystemClock
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit
import kotlin.math.abs
import kotlin.math.roundToInt

// One TCP writer consumes these ordered records, interleaved with RCP1 gamepad
// heartbeats. UI handling never writes to the network or waits on the queue.
internal class RemoteDesktopInput {
    private val queue = ArrayBlockingQueue<ByteArray>(128)
    @Volatile var enabled = false
        private set
    var directTouch = false
        private set
    @Volatile var sensitivity = 1f
    @Volatile var invertScroll = false
    fun selectTouch(direct: Boolean) { releaseAll();directTouch=direct }
    private var buttons = 0
    private var touching = false
    private var multi = false
    private var moved = false
    private var lastX = 0f
    private var lastY = 0f
    private var travel = 0f
    private var scroll = 0f
    private var downAt = 0L

    private fun record(kind: Int, a: Int = 0, b: Int = 0): ByteArray =
        ByteBuffer.allocate(24).order(ByteOrder.BIG_ENDIAN)
            .put(byteArrayOf(82, 75, 73, 49)).putInt(kind).putInt(a).putInt(b)
            .putInt(0).putInt(0).array() // RKI1

    fun configure(value: Boolean) {
        queue.clear()
        enabled = value
        buttons = 0
        touching = false
        if (value) send(6)
    }
    private fun send(kind: Int, a: Int = 0, b: Int = 0) {
        if (!enabled) return
        if (!queue.offer(record(kind, a, b))) {
            // Cancel stale events rather than allow a key/button to remain
            // down indefinitely if the network writer falls behind.
            queue.clear()
            buttons = 0
            touching = false
            queue.offer(record(6))
        }
    }
    fun poll(nanos: Long): ByteArray? = queue.poll(nanos.coerceAtLeast(0L), TimeUnit.NANOSECONDS)
    fun releaseAll() {
        buttons = 0
        touching = false
        if (enabled) {
            queue.clear()
            queue.offer(record(6))
        }
    }
    fun toggleTouch(): String {
        releaseAll()
        directTouch = !directTouch
        return if (directTouch) "Direct touch" else "Trackpad"
    }
    private fun vk(code: Int): Int? = when (code) {
        in KeyEvent.KEYCODE_A..KeyEvent.KEYCODE_Z -> 0x41 + code - KeyEvent.KEYCODE_A
        in KeyEvent.KEYCODE_0..KeyEvent.KEYCODE_9 -> 0x30 + code - KeyEvent.KEYCODE_0
        in KeyEvent.KEYCODE_F1..KeyEvent.KEYCODE_F12 -> 0x70 + code - KeyEvent.KEYCODE_F1
        in KeyEvent.KEYCODE_NUMPAD_0..KeyEvent.KEYCODE_NUMPAD_9 -> 0x60 + code - KeyEvent.KEYCODE_NUMPAD_0
        KeyEvent.KEYCODE_DEL -> 0x08
        KeyEvent.KEYCODE_TAB -> 0x09
        KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> 0x0d
        KeyEvent.KEYCODE_ESCAPE -> 0x1b
        KeyEvent.KEYCODE_SPACE -> 0x20
        KeyEvent.KEYCODE_PAGE_UP -> 0x21
        KeyEvent.KEYCODE_PAGE_DOWN -> 0x22
        KeyEvent.KEYCODE_MOVE_END -> 0x23
        KeyEvent.KEYCODE_MOVE_HOME -> 0x24
        KeyEvent.KEYCODE_DPAD_LEFT -> 0x25
        KeyEvent.KEYCODE_DPAD_UP -> 0x26
        KeyEvent.KEYCODE_DPAD_RIGHT -> 0x27
        KeyEvent.KEYCODE_DPAD_DOWN -> 0x28
        KeyEvent.KEYCODE_INSERT -> 0x2d
        KeyEvent.KEYCODE_FORWARD_DEL -> 0x2e
        KeyEvent.KEYCODE_META_LEFT -> 0x5b
        KeyEvent.KEYCODE_META_RIGHT -> 0x5c
        KeyEvent.KEYCODE_SHIFT_LEFT -> 0xa0
        KeyEvent.KEYCODE_SHIFT_RIGHT -> 0xa1
        KeyEvent.KEYCODE_CTRL_LEFT -> 0xa2
        KeyEvent.KEYCODE_CTRL_RIGHT -> 0xa3
        KeyEvent.KEYCODE_ALT_LEFT -> 0xa4
        KeyEvent.KEYCODE_ALT_RIGHT -> 0xa5
        KeyEvent.KEYCODE_CAPS_LOCK -> 0x14
        KeyEvent.KEYCODE_NUM_LOCK -> 0x90
        KeyEvent.KEYCODE_SCROLL_LOCK -> 0x91
        KeyEvent.KEYCODE_SEMICOLON -> 0xba
        KeyEvent.KEYCODE_EQUALS -> 0xbb
        KeyEvent.KEYCODE_COMMA -> 0xbc
        KeyEvent.KEYCODE_MINUS -> 0xbd
        KeyEvent.KEYCODE_PERIOD -> 0xbe
        KeyEvent.KEYCODE_SLASH -> 0xbf
        KeyEvent.KEYCODE_GRAVE -> 0xc0
        KeyEvent.KEYCODE_LEFT_BRACKET -> 0xdb
        KeyEvent.KEYCODE_BACKSLASH -> 0xdc
        KeyEvent.KEYCODE_RIGHT_BRACKET -> 0xdd
        KeyEvent.KEYCODE_APOSTROPHE -> 0xde
        KeyEvent.KEYCODE_NUMPAD_MULTIPLY -> 0x6a
        KeyEvent.KEYCODE_NUMPAD_ADD -> 0x6b
        KeyEvent.KEYCODE_NUMPAD_SUBTRACT -> 0x6d
        KeyEvent.KEYCODE_NUMPAD_DOT -> 0x6e
        KeyEvent.KEYCODE_NUMPAD_DIVIDE -> 0x6f
        else -> null
    }
    fun key(event: KeyEvent): Boolean {
        if (!enabled || !event.isFromSource(InputDevice.SOURCE_KEYBOARD) ||
            event.isFromSource(InputDevice.SOURCE_GAMEPAD)) return false
        val key = vk(event.keyCode) ?: return false
        when (event.action) {
            KeyEvent.ACTION_DOWN -> send(1, key, 1)
            KeyEvent.ACTION_UP -> send(1, key, 0)
            else -> return false
        }
        return true
    }
    fun text(value: String) {
        value.take(64).forEach { ch -> if (ch >= ' ') send(7, ch.code) }
    }
    fun tapKey(key: Int) { send(1,key,1); send(1,key,0) }
    // Press in order and release in reverse, so modifiers wrap the final key.
    fun tapChord(keys: IntArray) {
        for (key in keys) send(1,key,1)
        for (key in keys.reversedArray()) send(1,key,0)
    }
    private fun setButtons(newMask: Int) {
        val old = buttons
        buttons = newMask and 7
        for (bit in intArrayOf(1,2,4)) if ((old and bit) != (buttons and bit)) {
            send(4,bit,if ((buttons and bit) != 0) 1 else 0)
        }
    }
    private fun click(mask: Int) { setButtons(mask); setButtons(0) }
    private fun absolute(x: Float, y: Float, view: View) {
        if (view.width <= 1 || view.height <= 1) return
        send(3,(x / (view.width-1) * 65535).roundToInt().coerceIn(0,65535),
            (y / (view.height-1) * 65535).roundToInt().coerceIn(0,65535))
    }
    fun mouse(event: MotionEvent, view: View): Boolean {
        if (!enabled || !event.isFromSource(InputDevice.SOURCE_MOUSE)) return false
        when (event.actionMasked) {
            MotionEvent.ACTION_CANCEL, MotionEvent.ACTION_HOVER_EXIT -> setButtons(0)
            MotionEvent.ACTION_SCROLL -> {
                send(5,(event.getAxisValue(MotionEvent.AXIS_VSCROLL)*120f*(if(invertScroll)-1f else 1f)).roundToInt().coerceIn(-1200,1200))
            }
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_UP, MotionEvent.ACTION_MOVE,
            MotionEvent.ACTION_HOVER_MOVE, MotionEvent.ACTION_BUTTON_PRESS, MotionEvent.ACTION_BUTTON_RELEASE -> {
                absolute(event.x,event.y,view)
                val mask = event.buttonState and 7
                setButtons(if (event.actionMasked == MotionEvent.ACTION_UP) 0 else mask)
            }
            else -> return false
        }
        return true
    }
    fun touch(event: MotionEvent, view: View): Boolean {
        if (!enabled) return false
        if (event.isFromSource(InputDevice.SOURCE_MOUSE)) return mouse(event,view)
        if (!event.isFromSource(InputDevice.SOURCE_TOUCHSCREEN)) return false
        if (directTouch) {
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> { absolute(event.x,event.y,view); setButtons(1) }
                MotionEvent.ACTION_MOVE -> absolute(event.x,event.y,view)
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> setButtons(0)
            }
            return true
        }
        val scale = if (view.width > 0) 1920f / view.width else 1f
        val threshold = 8f * view.resources.displayMetrics.density
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                touching = true; multi = false; moved = false; travel = 0f; scroll = 0f
                lastX = event.x; lastY = event.y; downAt = SystemClock.uptimeMillis()
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                multi = true
                if (event.pointerCount >= 2) lastY = (event.getY(0) + event.getY(1))/2f
            }
            MotionEvent.ACTION_MOVE -> if (touching) {
                if (multi && event.pointerCount >= 2) {
                    val center = (event.getY(0)+event.getY(1))/2f
                    val dy = center-lastY
                    travel += abs(dy); scroll += dy; lastY = center
                    if (travel > threshold) moved = true
                    val ticks = (scroll / (threshold*3f)).toInt().coerceIn(-10,10)
                    if (ticks != 0) { send(5,ticks*120*(if(invertScroll)-1 else 1)); scroll -= ticks*threshold*3f }
                } else if (!multi) {
                    val dx=event.x-lastX; val dy=event.y-lastY
                    lastX=event.x; lastY=event.y; travel += abs(dx)+abs(dy)
                    if (travel > threshold) moved = true
                    if (moved) send(2,(dx*scale*sensitivity).roundToInt().coerceIn(-4096,4096),
                        (dy*scale*sensitivity).roundToInt().coerceIn(-4096,4096))
                }
            }
            MotionEvent.ACTION_UP -> {
                if (touching && !moved && SystemClock.uptimeMillis()-downAt < 350L) click(if (multi) 2 else 1)
                touching=false
            }
            MotionEvent.ACTION_CANCEL -> releaseAll()
        }
        return true
    }
}
