package com.example.velora

import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.math.abs
import kotlin.math.roundToInt
import kotlin.math.sign

/** One Android gamepad; complete snapshots so releases are not lost. */
internal class StreamingGamepad {
    private var deviceId = -1
    private var forwarding=true
    private var deadzone=0f
    private var invertLeftY=false
    private var invertRightY=false
    private var mapping=PAD_FLAGS.copyOf()
    @Synchronized
    fun settings(enabled:Boolean, dead:Int, left:Boolean, right:Boolean, map:IntArray) {
        neutralize()
        forwarding=enabled;deadzone=dead.coerceIn(0,35)/100f
        invertLeftY=left;invertRightY=right
        mapping=if(map.size==PAD_FLAGS.size && map.all{it==0||it in PAD_FLAGS})map.copyOf() else PAD_FLAGS.copyOf()
    }
    @Synchronized
    fun rawReport():String {
        val device=InputDevice.getDevice(deviceId)?.name ?: "No controller connected"
        return device+"\nButtons 0x"+(buttons or hat).toString(16)+"   LX "+"%.2f".format(lx)+" LY "+"%.2f".format(ly)+
            "\nRX "+"%.2f".format(rx)+" RY "+"%.2f".format(ry)+"   LT "+"%.2f".format(lt)+" RT "+"%.2f".format(rt)
    }
    companion object {
        val PAD_FLAGS=intArrayOf(0x1000,0x2000,0x4000,0x8000,0x0100,0x0200,0x0010,0x0020,0x0040,0x0080,0x0400,1,2,4,8)
        val PAD_NAMES=arrayOf("A","B","X","Y","LB","RB","Start","Back","Left stick","Right stick","Guide","D-pad up","D-pad down","D-pad left","D-pad right")
        fun mapped(flags:Int,map:IntArray):Int {
            var out=0
            PAD_FLAGS.forEachIndexed {i,flag->if(flags and flag!=0)out=out or map[i]}
            return out
        }
    }
    private var buttons = 0
    private var hat = 0
    private var lx = 0f
    private var ly = 0f
    private var rx = 0f
    private var ry = 0f
    private var lt = 0f
    private var rt = 0f
    private var digitalLT = false
    private var digitalRT = false

    private fun controller(device: InputDevice?): Boolean {
        val source = device?.sources ?: return false
        return (source and InputDevice.SOURCE_GAMEPAD) == InputDevice.SOURCE_GAMEPAD ||
            (source and InputDevice.SOURCE_JOYSTICK) == InputDevice.SOURCE_JOYSTICK
    }

    // RSP_HOTPLUG_V1: clearing button state need not forget the device identity.
    @Synchronized
    fun neutralize() {
        buttons = 0
        hat = 0
        lx = 0f; ly = 0f; rx = 0f; ry = 0f
        lt = 0f; rt = 0f
        digitalLT = false; digitalRT = false
    }

    @Synchronized
    fun reset() {
        neutralize()
        deviceId = -1
    }

    @Synchronized
    fun refreshDevices(removedId: Int = Int.MIN_VALUE) {
        if (deviceId >= 0 && deviceId != removedId && controller(InputDevice.getDevice(deviceId))) return
        reset()
        // Prefer the existing active device; otherwise select one connected pad.
        deviceId = InputDevice.getDeviceIds().firstOrNull {
            it >= 0 && it != removedId && controller(InputDevice.getDevice(it))
        } ?: -1
    }

    @Synchronized
    fun deviceChanged(id: Int) {
        if (deviceId == id) neutralize()
        refreshDevices()
    }

    private fun adopt(id: Int): Boolean {
        if (deviceId != -1 && !controller(InputDevice.getDevice(deviceId))) reset()
        if (deviceId == -1) deviceId = id
        return deviceId == id
    }

    private fun flag(key: Int): Int = when (key) {
        KeyEvent.KEYCODE_DPAD_UP -> 0x0001
        KeyEvent.KEYCODE_DPAD_DOWN -> 0x0002
        KeyEvent.KEYCODE_DPAD_LEFT -> 0x0004
        KeyEvent.KEYCODE_DPAD_RIGHT -> 0x0008
        KeyEvent.KEYCODE_BUTTON_START -> 0x0010
        KeyEvent.KEYCODE_BUTTON_SELECT -> 0x0020
        KeyEvent.KEYCODE_BUTTON_THUMBL -> 0x0040
        KeyEvent.KEYCODE_BUTTON_THUMBR -> 0x0080
        KeyEvent.KEYCODE_BUTTON_L1 -> 0x0100
        KeyEvent.KEYCODE_BUTTON_R1 -> 0x0200
        KeyEvent.KEYCODE_BUTTON_MODE -> 0x0400
        KeyEvent.KEYCODE_BUTTON_A -> 0x1000
        KeyEvent.KEYCODE_BUTTON_B -> 0x2000
        KeyEvent.KEYCODE_BUTTON_X -> 0x4000
        KeyEvent.KEYCODE_BUTTON_Y -> 0x8000
        else -> 0
    }

    @Synchronized
    fun key(event: KeyEvent): Boolean {
        val d = event.device ?: return false
        if (!controller(d)) return false
        val bit = flag(event.keyCode)
        if (bit == 0 && event.keyCode !in listOf(KeyEvent.KEYCODE_BUTTON_L2, KeyEvent.KEYCODE_BUTTON_R2)) return false
        if (event.action != KeyEvent.ACTION_DOWN && event.action != KeyEvent.ACTION_UP) return false
        if (!adopt(d.id)) return true
        val pressed = event.action == KeyEvent.ACTION_DOWN
        if (event.keyCode == KeyEvent.KEYCODE_BUTTON_L2) digitalLT = pressed
        else if (event.keyCode == KeyEvent.KEYCODE_BUTTON_R2) digitalRT = pressed
        else if (pressed) buttons = buttons or bit
        else buttons = buttons and bit.inv()
        return true
    }

    private fun range(e: MotionEvent, axis: Int): InputDevice.MotionRange? =
        e.device?.getMotionRange(axis, e.source) ?: e.device?.getMotionRange(axis)

    private fun centered(e: MotionEvent, axis: Int): Float {
        val r = range(e, axis) ?: return 0f
        val span = (r.max - r.min) / 2f
        if (span <= 0) return 0f
        val raw = ((e.getAxisValue(axis) - (r.max + r.min)/2f)/span).coerceIn(-1f,1f)
        val dead = maxOf(r.flat/span,deadzone).coerceIn(0.01f,0.95f)
        return if (abs(raw) <= dead) 0f else sign(raw) * (abs(raw)-dead)/(1f-dead)
    }

    private fun trigger(e: MotionEvent, vararg axes: Int): Float {
        for (axis in axes) {
            val r = range(e,axis) ?: continue
            if (r.max > r.min)
                return ((e.getAxisValue(axis)-r.min)/(r.max-r.min)).coerceIn(0f,1f)
        }
        return 0f
    }

    @Synchronized
    fun motion(e: MotionEvent): Boolean {
        val d = e.device ?: return false
        if (!controller(d) || (e.source and InputDevice.SOURCE_JOYSTICK) != InputDevice.SOURCE_JOYSTICK ||
            e.actionMasked != MotionEvent.ACTION_MOVE) return false
        if (!adopt(d.id)) return true
        lx = centered(e, MotionEvent.AXIS_X)
        ly = -centered(e, MotionEvent.AXIS_Y)
        val zr = range(e, MotionEvent.AXIS_Z) != null && range(e, MotionEvent.AXIS_RZ) != null
        rx = centered(e, if (zr) MotionEvent.AXIS_Z else MotionEvent.AXIS_RX)
        ry = -centered(e, if (zr) MotionEvent.AXIS_RZ else MotionEvent.AXIS_RY)
        lt = trigger(e, MotionEvent.AXIS_LTRIGGER, MotionEvent.AXIS_BRAKE)
        rt = trigger(e, MotionEvent.AXIS_RTRIGGER, MotionEvent.AXIS_GAS)
        val hx = centered(e, MotionEvent.AXIS_HAT_X)
        val hy = centered(e, MotionEvent.AXIS_HAT_Y)
        hat = 0
        if (hy < -0.5f) hat = hat or 1
        if (hy > 0.5f) hat = hat or 2
        if (hx < -0.5f) hat = hat or 4
        if (hx > 0.5f) hat = hat or 8
        return true
    }

    private fun stick(n: Float): Short =
        (n.coerceIn(-1f,1f) * (if (n < 0) 32768f else 32767f)).roundToInt().toShort()

    @Synchronized
    fun packet(sequence: Int): ByteArray {
        if (deviceId >= 0 && !controller(InputDevice.getDevice(deviceId))) refreshDevices(deviceId)
        return ByteBuffer.allocate(24).order(ByteOrder.BIG_ENDIAN).apply {
            putInt(0x52435031) // RCP1
            putInt(sequence)
            putShort((if(forwarding)mapped(buttons or hat,mapping)else 0).toShort())
            put((if(!forwarding)0 else if (digitalLT) 255 else (lt * 255).roundToInt()).toByte())
            put((if(!forwarding)0 else if (digitalRT) 255 else (rt * 255).roundToInt()).toByte())
            putShort(stick(if(forwarding)lx else 0f)); putShort(stick(if(!forwarding)0f else if(invertLeftY)-ly else ly))
            putShort(stick(if(forwarding)rx else 0f)); putShort(stick(if(!forwarding)0f else if(invertRightY)-ry else ry))
            put((if (forwarding && deviceId >= 0) 1 else 0).toByte())
            put(byteArrayOf(0, 0, 0))
        }.array()
    }
}
