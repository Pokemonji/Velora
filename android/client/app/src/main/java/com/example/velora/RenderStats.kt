package com.example.velora

import android.media.MediaCodec
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import java.util.Locale

// This measures phone-side complete-picture arrival to MediaCodec's surface
// render timestamp. It is NOT network latency or input-to-photon latency.
internal class RenderStats {
    private val lock = Any()
    private val thread = HandlerThread("Velora-render-stats").apply { start() }
    private val handler = Handler(thread.looper)
    private val arrivals = LinkedHashMap<Long, Long>()
    private var generation = 0L
    private var callbacksSupported = false
    private var surfaceCount = 0L
    private var delayCount = 0L
    private var delaySum = 0L
    private var delayMax = 0L
    private var lastAt = System.nanoTime()
    private var lastReceived = 0L
    private var lastReleased = 0L
    private var lastSurface = 0L

    fun invalidate() = synchronized(lock) {
        generation++
        callbacksSupported = false
        arrivals.clear()
    }

    fun attach(codec: MediaCodec) {
        if (Build.VERSION.SDK_INT < 23) return
        val token = synchronized(lock) { generation++; arrivals.clear(); generation }
        val ok = runCatching {
            codec.setOnFrameRenderedListener({ _, pts, nanos ->
                synchronized(lock) {
                    if (generation == token) {
                        surfaceCount++
                        val received = arrivals.remove(pts)
                        if (received != null && nanos >= received && nanos-received < 10_000_000_000L) {
                            val delay = nanos-received
                            delayCount++
                            delaySum += delay
                            delayMax = maxOf(delayMax,delay)
                        }
                    }
                    Unit
                }
            }, handler)
        }.isSuccess
        synchronized(lock) { if (generation == token) callbacksSupported = ok }
    }

    fun note(pts: Long, arrivalNanos: Long) = synchronized(lock) {
        if (callbacksSupported) {
            if (arrivals.size >= 128) arrivals.remove(arrivals.keys.first())
            arrivals[pts] = arrivalNanos
        }
        Unit
    }

    fun line(received: Long, released: Long): String = synchronized(lock) {
        val now = System.nanoTime()
        val seconds = ((now-lastAt)/1e9).coerceAtLeast(0.001)
        val rx = (received-lastReceived)/seconds
        val output = (released-lastReleased)/seconds
        val surface = (surfaceCount-lastSurface)/seconds
        val fps = if (callbacksSupported) String.format(Locale.US,"%.0f",surface) else "-"
        val local = if (delayCount > 0)
            String.format(Locale.US,"%.1f ms avg / %.1f max",delaySum/delayCount/1e6,delayMax/1e6)
            else "-"
        lastAt=now; lastReceived=received; lastReleased=released; lastSurface=surfaceCount
        delayCount=0; delaySum=0; delayMax=0
        String.format(Locale.US,"RX %.0f | submit %.0f | observed cb %s FPS\nPhone AU to render callback: %s",rx,output,fps,local)
    }
    fun close() { invalidate(); thread.quitSafely() }
}
