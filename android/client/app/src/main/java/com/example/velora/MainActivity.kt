package com.example.velora

import android.app.Activity
import android.content.Context
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.hardware.input.InputManager
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.Gravity
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.WindowInsets
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import java.util.Locale
import kotlin.math.abs
import kotlin.math.max
import kotlin.math.sign

private data class PadState(
    val buttons: MutableSet<Int> = mutableSetOf(),
    var lx: Float = 0f,
    var ly: Float = 0f,
    var rx: Float = 0f,
    var ry: Float = 0f,
    var lt: Float = 0f,
    var rt: Float = 0f,
    var hatX: Float = 0f,
    var hatY: Float = 0f
)

class MainActivity : Activity(), InputManager.InputDeviceListener {
    private lateinit var manager: InputManager
    private lateinit var status: TextView
    private lateinit var cards: LinearLayout
    private val states = sortedMapOf<Int, PadState>()
    private val displays = mutableMapOf<Int, TextView>()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        manager = getSystemService(Context.INPUT_SERVICE) as InputManager

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(Color.rgb(17, 24, 33))
            setPadding(dp(20), dp(20), dp(20), dp(20))
        }
        root.setOnApplyWindowInsetsListener { v, insets ->
            if (android.os.Build.VERSION.SDK_INT >= 30) {
                val bars = insets.getInsets(WindowInsets.Type.systemBars())
                v.setPadding(dp(20) + bars.left, dp(20) + bars.top,
                    dp(20) + bars.right, dp(20) + bars.bottom)
            } else {
                @Suppress("DEPRECATION")
                v.setPadding(dp(20) + insets.systemWindowInsetLeft,
                    dp(20) + insets.systemWindowInsetTop,
                    dp(20) + insets.systemWindowInsetRight,
                    dp(20) + insets.systemWindowInsetBottom)
            }
            insets
        }
        val heading = label("Velora", 26, 0xFFF2F5F8.toInt(), true)
        root.addView(heading)
        root.addView(label("Controller input test", 17, 0xFF66D9BE.toInt(), true), space(4))
        status = label("", 15, 0xFFB4C0CE.toInt())
        root.addView(status, space(12))
        root.addView(android.widget.Button(this).apply {
            text = "Video stream"
            setOnClickListener {
                startActivity(android.content.Intent(this@MainActivity, StreamActivity::class.java))
            }
        }, space(8))
        val scroll = ScrollView(this).apply { isFillViewport = true }
        cards = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        scroll.addView(cards)
        root.addView(scroll, LinearLayout.LayoutParams(-1, 0, 1f))
        setContentView(root)
        root.requestApplyInsets()
    }

    override fun onResume() {
        super.onResume()
        manager.registerInputDeviceListener(this, Handler(Looper.getMainLooper()))
        refreshDevices()
    }

    override fun onPause() {
        manager.unregisterInputDeviceListener(this)
        clearStates()
        super.onPause()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus && ::cards.isInitialized) clearStates()
    }

    override fun onInputDeviceAdded(deviceId: Int) = refreshDevices()
    override fun onInputDeviceRemoved(deviceId: Int) = refreshDevices()
    override fun onInputDeviceChanged(deviceId: Int) {
        states.remove(deviceId)
        refreshDevices()
    }

    private fun isController(device: InputDevice?): Boolean {
        val sources = device?.sources ?: return false
        return (sources and InputDevice.SOURCE_GAMEPAD) == InputDevice.SOURCE_GAMEPAD ||
            (sources and InputDevice.SOURCE_JOYSTICK) == InputDevice.SOURCE_JOYSTICK
    }

    private fun refreshDevices() {
        val devices = manager.inputDeviceIds.toList().mapNotNull { manager.getInputDevice(it) }
            .filter { isController(it) }
            .sortedBy { it.id }
        val active = devices.map { it.id }.toSet()
        states.keys.retainAll(active)
        cards.removeAllViews()
        displays.clear()
        status.text = if (devices.isEmpty()) {
            "No controller detected. Pair a Bluetooth gamepad or connect one with USB, then return here."
        } else {
            "${devices.size} controller(s) connected. Move sticks and press buttons to test."
        }
        for (device in devices) {
            states.getOrPut(device.id) { PadState() }
            val card = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                setPadding(dp(16), dp(16), dp(16), dp(16))
                background = GradientDrawable().apply {
                    setColor(0xFF202B38.toInt())
                    cornerRadius = dp(14).toFloat()
                }
            }
            card.addView(label(device.name.ifBlank { "Gamepad" }, 18, 0xFFF2F5F8.toInt(), true))
            card.addView(label("Device ${device.id}", 12, 0xFFB4C0CE.toInt()), space(4))
            val reading = label("", 15, 0xFFE1EBF1.toInt()).apply {
                typeface = Typeface.MONOSPACE
                setLineSpacing(dp(4).toFloat(), 1f)
            }
            card.addView(reading, space(10))
            cards.addView(card, space(16))
            displays[device.id] = reading
            updateCard(device.id)
        }
    }

    private fun clearStates() {
        for (id in states.keys.toList()) {
            states[id] = PadState()
            updateCard(id)
        }
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        val device = event.device
        val key = event.keyCode
        val dpad = key in listOf(
            KeyEvent.KEYCODE_DPAD_UP, KeyEvent.KEYCODE_DPAD_DOWN,
            KeyEvent.KEYCODE_DPAD_LEFT, KeyEvent.KEYCODE_DPAD_RIGHT,
            KeyEvent.KEYCODE_DPAD_CENTER
        )
        if (device != null && isController(device) && (KeyEvent.isGamepadButton(key) || dpad)) {
            if (!displays.containsKey(device.id)) refreshDevices()
            val state = states.getOrPut(device.id) { PadState() }
            when (event.action) {
                KeyEvent.ACTION_DOWN -> state.buttons.add(key)
                KeyEvent.ACTION_UP -> state.buttons.remove(key)
                else -> return super.dispatchKeyEvent(event)
            }
            updateCard(device.id)
            return true
        }
        return super.dispatchKeyEvent(event)
    }

    override fun onGenericMotionEvent(event: MotionEvent): Boolean {
        val device = event.device
        if (device == null || !isController(device) ||
            (event.source and InputDevice.SOURCE_JOYSTICK) != InputDevice.SOURCE_JOYSTICK ||
            event.actionMasked != MotionEvent.ACTION_MOVE) {
            return super.onGenericMotionEvent(event)
        }
        if (!displays.containsKey(device.id)) refreshDevices()
        val state = states.getOrPut(device.id) { PadState() }
        state.lx = centered(event, MotionEvent.AXIS_X)
        state.ly = -centered(event, MotionEvent.AXIS_Y)
        val useZ = range(event, MotionEvent.AXIS_Z) != null &&
            range(event, MotionEvent.AXIS_RZ) != null
        state.rx = centered(event, if (useZ) MotionEvent.AXIS_Z else MotionEvent.AXIS_RX)
        state.ry = -centered(event, if (useZ) MotionEvent.AXIS_RZ else MotionEvent.AXIS_RY)
        state.lt = trigger(event, MotionEvent.AXIS_LTRIGGER, MotionEvent.AXIS_BRAKE)
        state.rt = trigger(event, MotionEvent.AXIS_RTRIGGER, MotionEvent.AXIS_GAS)
        state.hatX = centered(event, MotionEvent.AXIS_HAT_X)
        state.hatY = centered(event, MotionEvent.AXIS_HAT_Y)
        updateCard(device.id)
        return true
    }

    private fun range(event: MotionEvent, axis: Int): InputDevice.MotionRange? =
        event.device?.getMotionRange(axis, event.source)
            ?: event.device?.getMotionRange(axis)

    private fun centered(event: MotionEvent, axis: Int): Float {
        val r = range(event, axis) ?: return 0f
        val halfSpan = (r.max - r.min) / 2f
        if (halfSpan <= 0f) return 0f
        val midpoint = (r.min + r.max) / 2f
        val raw = ((event.getAxisValue(axis) - midpoint) / halfSpan).coerceIn(-1f, 1f)
        val deadzone = (r.flat / halfSpan).coerceIn(0.01f, 0.95f)
        return if (abs(raw) <= deadzone) 0f
        else sign(raw) * ((abs(raw) - deadzone) / (1f - deadzone))
    }

    private fun trigger(event: MotionEvent, vararg axes: Int): Float {
        for (axis in axes) {
            val r = range(event, axis) ?: continue
            val span = r.max - r.min
            if (span > 0f) {
                return ((event.getAxisValue(axis) - r.min) / span).coerceIn(0f, 1f)
            }
        }
        return 0f
    }

    private fun updateCard(id: Int) {
        val s = states[id] ?: return
        val pressed = s.buttons.map { KeyEvent.keyCodeToString(it)
            .removePrefix("KEYCODE_BUTTON_").removePrefix("KEYCODE_") }.sorted()
        val dpad = buildList {
            if (s.hatY < -0.5f || KeyEvent.KEYCODE_DPAD_UP in s.buttons) add("UP")
            if (s.hatY > 0.5f || KeyEvent.KEYCODE_DPAD_DOWN in s.buttons) add("DOWN")
            if (s.hatX < -0.5f || KeyEvent.KEYCODE_DPAD_LEFT in s.buttons) add("LEFT")
            if (s.hatX > 0.5f || KeyEvent.KEYCODE_DPAD_RIGHT in s.buttons) add("RIGHT")
        }
        val leftTrigger = max(s.lt, if (KeyEvent.KEYCODE_BUTTON_L2 in s.buttons) 1f else 0f)
        val rightTrigger = max(s.rt, if (KeyEvent.KEYCODE_BUTTON_R2 in s.buttons) 1f else 0f)
        val value = buildString {
            appendLine("Left stick   X ${fmt(s.lx)}  Y ${fmt(s.ly)}")
            appendLine("Right stick  X ${fmt(s.rx)}  Y ${fmt(s.ry)}")
            appendLine("Left trigger  ${(leftTrigger * 100).toInt()}%")
            appendLine("Right trigger ${(rightTrigger * 100).toInt()}%")
            appendLine("D-pad:   ${dpad.joinToString(" + ").ifEmpty { "neutral" }}")
            append("Buttons: ${pressed.joinToString(", ").ifEmpty { "none" }}")
        }
        displays[id]?.let { if (it.text.toString() != value) it.text = value }
    }

    private fun label(text: String, size: Int, color: Int, bold: Boolean = false) =
        TextView(this).apply {
            this.text = text
            textSize = size.toFloat()
            setTextColor(color)
            gravity = Gravity.START
            if (bold) setTypeface(typeface, Typeface.BOLD)
        }

    private fun space(top: Int) = LinearLayout.LayoutParams(-1, -2).apply {
        topMargin = dp(top)
    }

    private fun dp(value: Int) = (value * resources.displayMetrics.density + 0.5f).toInt()
    private fun fmt(value: Float) = String.format(Locale.US, "%+.2f", value)
}
