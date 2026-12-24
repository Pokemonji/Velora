package com.example.velora

import android.app.Activity
import android.content.Context
import android.content.pm.PackageManager
import android.graphics.Color
import android.media.MediaCodec
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.view.Gravity
import android.view.View
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.WindowManager
import android.widget.Button
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.SocketTimeoutException
import java.net.ServerSocket
import java.net.Socket
import java.io.InputStream
import android.widget.CheckBox
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.min

private const val PORT = 47990
private const val HEADER = 32
private const val PAYLOAD = 1168
private const val MAX_FRAME = 4 * 1024 * 1024
private const val LOCAL_PERMISSION = "android.permission.ACCESS_LOCAL_NETWORK"

private data class VideoFrame(
    val id: Long, val pts: Long, val width: Int, val height: Int,
    val key: Boolean, val data: ByteArray
)

private class Assembly(
    val id: Long, val pts: Long, val width: Int, val height: Int,
    val key: Boolean, val count: Int, val size: Int
) {
    val bytes = ByteArray(size)
    val seen = BooleanArray(count)
    var received = 0
}

private class Reassembler {
    private val partial = sortedMapOf<Long, Assembly>()
    private var lastDelivered = -1L

    fun accept(packet: DatagramPacket): VideoFrame? {
        if (packet.length < HEADER || packet.length > HEADER + PAYLOAD) return null
        val b = ByteBuffer.wrap(packet.data, packet.offset, packet.length)
            .slice().order(ByteOrder.BIG_ENDIAN)
        if (b.int != 0x52535031) return null
        val id = b.int.toLong() and 0xffffffffL
        val pts = b.long
        val index = b.short.toInt() and 0xffff
        val count = b.short.toInt() and 0xffff
        val size = b.int
        val width = b.short.toInt() and 0xffff
        val height = b.short.toInt() and 0xffff
        val key = (b.get().toInt() and 1) != 0
        if (id <= lastDelivered || pts < 0 || size !in 1..MAX_FRAME ||
            width !in 1..4096 || height !in 1..2160) return null
        if (count != (size + PAYLOAD - 1) / PAYLOAD || index >= count) return null
        val offset = index * PAYLOAD
        val length = min(PAYLOAD, size - offset)
        if (packet.length != HEADER + length) return null
        if (!partial.containsKey(id)) {
            // Bound memory; do not keep growing a queue under loss.
            if (partial.size >= 4) partial.remove(partial.firstKey())
            partial[id] = Assembly(id, pts, width, height, key, count, size)
        }
        val a = partial[id] ?: return null
        if (a.pts != pts || a.width != width || a.height != height ||
            a.key != key || a.count != count || a.size != size) return null
        if (!a.seen[index]) {
            System.arraycopy(packet.data, packet.offset + HEADER, a.bytes, offset, length)
            a.seen[index] = true
            a.received++
        }
        if (a.received != a.count) return null

        // Completed newer pictures take priority over incomplete obsolete pictures.
        lastDelivered = id
        partial.keys.filter { it <= id }.forEach { partial.remove(it) }
        return VideoFrame(id, pts, width, height, key, a.bytes)
    }
}

private fun annexBNals(bytes: ByteArray): List<ByteArray> {
    val starts = mutableListOf<Pair<Int,Int>>()
    var i = 0
    while (i + 2 < bytes.size) {
        val prefix = when {
            i + 3 < bytes.size && bytes[i] == 0.toByte() && bytes[i+1] == 0.toByte() &&
                bytes[i+2] == 0.toByte() && bytes[i+3] == 1.toByte() -> 4
            bytes[i] == 0.toByte() && bytes[i+1] == 0.toByte() &&
                bytes[i+2] == 1.toByte() -> 3
            else -> 0
        }
        if (prefix == 0) i++ else { starts.add(i to i + prefix); i += prefix }
    }
    return starts.mapIndexedNotNull { index, start ->
        val end = starts.getOrNull(index + 1)?.first ?: bytes.size
        if (end <= start.second) null else byteArrayOf(0,0,0,1) +
            bytes.copyOfRange(start.second, end)
    }
}

private class AvcDecoder(private val surface: Surface, private val settings: DecodeSettings, private val offer:()->NegotiatedDecoder?={null}) {
    // RSP_STARTUP_V1: record actual decoder resets instead of hiding them.
    var resets = 0L
        private set
    private var codec: MediaCodec? = null
    private var width = 0
    private var height = 0
    private var lastId = -1L
    private val bufferInfo = MediaCodec.BufferInfo()
    private val metrics = RenderStats()
    fun metricsLine(received: Long) = metrics.line(received, rendered)
    fun close() { reset(); metrics.close() }
    var rendered = 0L
        private set
    var codecName = ""
        private set

    fun reset(reason: String = "session ended") {
        val old = codec
        codec = null
        metrics.invalidate()
        if (old != null) {
            resets++
            android.util.Log.i("VeloraStartup", "Decoder reset: $reason (total=$resets)")
            try { old.stop() } catch (_: Exception) {}
            try { old.release() } catch (_: Exception) {}
        }
    }

    private fun start(frame: VideoFrame): Boolean {
        val nals = annexBNals(frame.data)
        val sps = nals.firstOrNull { it.size > 4 && (it[4].toInt() and 31) == 7 } ?: return false
        val pps = nals.firstOrNull { it.size > 4 && (it[4].toInt() and 31) == 8 } ?: return false
        val format = MediaFormat.createVideoFormat("video/avc", frame.width, frame.height)
        format.setInteger(MediaFormat.KEY_FRAME_RATE, offer()?.fps ?: 60)
        if (Build.VERSION.SDK_INT >= 23) format.setInteger(MediaFormat.KEY_OPERATING_RATE, offer()?.fps ?: 60)
        format.setByteBuffer("csd-0", ByteBuffer.wrap(sps))
        format.setByteBuffer("csd-1", ByteBuffer.wrap(pps))
        format.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE,(frame.data.size*2).coerceIn(262144,4194304))
        fun configure(c: MediaCodec, requestLowLatency: Boolean): MediaCodec {
            try {
                if (Build.VERSION.SDK_INT >= 30) {
                    format.removeKey(MediaFormat.KEY_LOW_LATENCY)
                    val supported = requestLowLatency && runCatching {
                        c.codecInfo.getCapabilitiesForType("video/avc").isFeatureSupported(
                            android.media.MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)
                    }.getOrDefault(false)
                    if (supported) format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                    android.util.Log.i("VeloraStartup", "Decoder ${c.name}: low latency requested=$supported")
                }
                c.configure(format, surface, null, 0)
                c.start()
                return c
            } catch (e: Exception) {
                try { c.release() } catch (_: Exception) {}
                throw e
            }
        }
        val configStart = System.nanoTime()
        val decoder = configureAvc(settings,frame.width,frame.height,offer(),::configure)
        android.util.Log.i("VeloraStartup",
            "Decoder configured in ${(System.nanoTime() - configStart) / 1_000_000L} ms")
        codec = decoder
        metrics.attach(decoder)
        codecName = decoder.name
        width = frame.width
        height = frame.height
        return true
    }

    fun offer(frame: VideoFrame, waitNanos: Long = 250_000_000L,
        arrivalNanos: Long = System.nanoTime()): Boolean {
        // Loss of a complete access unit invalidates inter-frame references.
        if ((lastId >= 0 && frame.id != lastId + 1) ||
            frame.width != width || frame.height != height) reset("frame gap or resolution change")
        lastId = frame.id
        if (codec == null && (!frame.key || !start(frame))) return false

        val current = codec ?: return false
        // A briefly busy decoder is normal, particularly just after configuration.
        // Drain its output while waiting for input instead of losing reference frames.
        val deadline = System.nanoTime() + waitNanos
        var index: Int
        do {
            drain()
            index = current.dequeueInputBuffer(5000)
        } while (index < 0 && System.nanoTime() < deadline)
        if (index < 0) {
            reset("no input buffer within ${waitNanos / 1_000_000L} ms")
            return false
        }
        val input = current.getInputBuffer(index)
        if (input == null || input.capacity() < frame.data.size) {
            reset("input buffer too small: frame ${frame.data.size} bytes, capacity ${input?.capacity()}")
            return false
        }
        input.clear()
        input.put(frame.data)
        metrics.note(frame.pts, arrivalNanos)
        current.queueInputBuffer(index, 0, frame.data.size, frame.pts, 0)
        drain()
        return true
    }

    fun drain() {
        val current = codec ?: return
        repeat(8) {
            val index = current.dequeueOutputBuffer(bufferInfo, 0)
            if (index >= 0) {
                current.releaseOutputBuffer(index, System.nanoTime())
                rendered++
            } else if (index != MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                return
            }
        }
    }
}

private class VideoReceiver(
    private val host: InetAddress,
    private val local: InetAddress,
    private val surface: Surface,
    private val useTcp: Boolean,
    private val port: Int,
    private val decodeSettings: DecodeSettings,
    private val gamepad: StreamingGamepad,
    private val desktop: RemoteDesktopInput,
    private val videoSize: (Int, Int) -> Unit,
    private val notify: (String) -> Unit,
    private val health: CapabilityProbe,
    private val retryAttempt: Boolean,
    private val finished: (String?) -> Unit
) {
    private val active = AtomicBoolean(true)
    @Volatile private var socket: DatagramSocket? = null
    @Volatile private var server: ServerSocket? = null
    @Volatile private var connection: Socket? = null
    private var thread: Thread? = null
    @Volatile private var reportedWidth = 0
    @Volatile private var reportedHeight = 0
    private fun reportSize(w: Int, h: Int) {
        if (w > 0 && h > 0 && (w != reportedWidth || h != reportedHeight)) {
            reportedWidth = w
            reportedHeight = h
            videoSize(w,h)
        }
    }

    fun start() {
        thread = Thread({ run() }, "Velora-video").also { it.start() }
    }

    fun stop() {
        active.set(false)
        socket?.close()
        try { connection?.close() } catch (_: Exception) {}
        try { server?.close() } catch (_: Exception) {}
    }

    private fun runTcp() {
        // RSP_HYBRID_V1: the TCP session negotiates the video transport.
        var hybridSocket: DatagramSocket? = null
        // RSP_SPLIT_RX_V1: immutable statistics snapshots and bounded decoder handoff
        var hybridSummary: String? = null
        var hybridDetail: String? = null
        // RSP_ASYNC_RENDER_V1: asynchronous codec is used only for negotiated UDP video.
        var hybridRenderer: HybridAsyncRenderer? = null
        var transport = "TCP"
        val requestKeyframe = AtomicBoolean(false)
        val decoder = AvcDecoder(surface,decodeSettings){health.accepted}
        var listener: ServerSocket? = null
        var peer: Socket? = null
        var outgoing: Thread? = null
        var packets = 0L
        var complete = 0L
        var keyframes = 0L
        var decoding = false
        var lastReport = System.nanoTime()
        var connectedAt = 0L
        var firstPacketMs = -1L
        var firstFrameMs = -1L
        var firstKeyMs = -1L
        var firstOutputMs = -1L
        var failure: String? = null
        fun elapsedMs(): Long = (System.nanoTime() - connectedAt) / 1_000_000L
        fun stamp(label: String): Long {
            val elapsed = elapsedMs()
            android.util.Log.i("VeloraStartup", "$label: $elapsed ms")
            return elapsed
        }

        fun report(force: Boolean = false) {
            if ((hybridRenderer?.snapshot()?.released ?: decoder.rendered) > 0 && firstOutputMs < 0) {
                firstOutputMs = stamp("First output released to Surface")
                health.phase="PLAYING"
            }
            if (connectedAt!=0L && firstOutputMs<0 && elapsedMs()>12000 && active.get()) {
                throw IllegalStateException("No decoded output after 12 seconds; frames=$complete, IDR=$keyframes")
            }
            val now = System.nanoTime()
            if (!force && now - lastReport < 1_000_000_000L) return
            val state = if (decoding) decoder.codecName else "Waiting for H.264 keyframe"
            fun ms(value: Long) = if (value < 0) "-" else "${value}ms"
            val perf = hybridRenderer?.metricsLine(complete) ?: decoder.metricsLine(complete)
            val detail = hybridSummary ?: "$transport | $state | frames: $complete | IDR: $keyframes | output: ${decoder.rendered} | resets: ${decoder.resets}"
            val extra = hybridDetail?.let { "$it\n" } ?: ""
            notify("$perf\n$detail\n$extra"+
                "Startup: packet ${ms(firstPacketMs)} | frame ${ms(firstFrameMs)} | IDR ${ms(firstKeyMs)} | output ${ms(firstOutputMs)}")
            lastReport = now
        }

        // Retain the partially read TCP message across idle timeouts.
        // This also lets MediaCodec output drain even when the desktop stops changing.
        fun readExact(input: InputStream, bytes: ByteArray, length: Int): Boolean {
            var offset = 0
            while (active.get() && offset < length) {
                try {
                    val n = input.read(bytes, offset, length - offset)
                    if (n < 0) return false
                    offset += n
                } catch (_: SocketTimeoutException) {
                    decoder.drain()
                    report()
                }
            }
            return offset == length
        }

        try {
            if (!active.get()) return
            val listening = ServerSocket()
            listener = listening
            server = listening
            listening.reuseAddress = true
            listening.soTimeout = 500
            // UDP and TCP can listen on the same port. If UDP cannot bind,
            // TCP continues normally; only a requested UDP session fails.
            var candidate: DatagramSocket? = null
            try {
                val udp = DatagramSocket(null)
                candidate = udp
                udp.receiveBufferSize = 2 * 1024 * 1024
                udp.soTimeout = 8
                udp.bind(InetSocketAddress(this.local,port))
                hybridSocket = udp
                socket = udp
            } catch (e: Exception) {
                candidate?.close()
                android.util.Log.w("VeloraUDP", "UDP bind failed; TCP available", e)
            }
            listening.bind(InetSocketAddress(local,port))
            health.phase=if(retryAttempt) "RETRY_READY" else "READY"
            notify("Secure VPN listening on $port — start paired Windows host")
            val listenStart=System.nanoTime()
            while (active.get() && surface.isValid && peer == null) {
                if(retryAttempt && System.nanoTime()-listenStart>20_000_000_000L)
                    throw IllegalStateException("Recovery timed out; start both apps again.")

                try {
                    val accepted = listening.accept()
                    if (accepted.inetAddress == host && health.authorized) {
                        peer = accepted
                        connection = accepted
                    } else {
                        accepted.close()
                    }
                } catch (_: SocketTimeoutException) {}
            }
            val connected = peer ?: return
            connectedAt = System.nanoTime()
            health.phase="ACTIVE"
            if (!active.get()) return
            connected.soTimeout = 5
            connected.tcpNoDelay = true
            outgoing = Thread({
                try {
                    val output = connected.getOutputStream()
                    var sequence = 0
                    var nextPad = System.nanoTime()
                    while (active.get() && !connected.isClosed) {
                        val now = System.nanoTime()
                        if (now >= nextPad) {
                            output.write(gamepad.packet(sequence++))
                            if (requestKeyframe.getAndSet(false)) {
                                val feedback = ByteArray(24)
                                feedback[0] = 0x52; feedback[1] = 0x4b
                                feedback[2] = 0x55; feedback[3] = 0x31 // RKU1
                                output.write(feedback)
                            }
                            nextPad = System.nanoTime() + 8_000_000L
                        }
                        // A keyboard/mouse event wakes the writer immediately;
                        // controller state gets sampled every ~8 ms.
                        val packet = desktop.poll(nextPad-System.nanoTime())
                        if (packet != null) output.write(packet)
                    }
                } catch (e: Exception) {
                    if (active.get()) {
                        android.util.Log.w("VeloraControl", "Control writer failed", e)
                        connected.close()
                    }
                }
            }, "Velora-controller").also { it.start() }
            val input = connected.getInputStream()
            val reassembler = Reassembler()
            val sizeBytes = ByteArray(2)
            val buffer = ByteArray(1200)
            notify("Paired Tailscale connection — waiting for H.264")
            while (active.get() && surface.isValid) {
                if (!readExact(input, sizeBytes, 2)) break
                val size = ((sizeBytes[0].toInt() and 255) shl 8) or
                    (sizeBytes[1].toInt() and 255)
                if (size == 0) {
                    // The TCP host announces an optional UDP video socket.
                    // UDP was bound before accepting TCP, so early packets can queue.
                    val hello = ByteArray(6)
                    if (!readExact(input, hello, hello.size)) break
                    val h = ByteBuffer.wrap(hello).order(ByteOrder.BIG_ENDIAN)
                    require(h.int == 0x52535055) { "Unknown video transport handshake" }
                    val sourcePort = h.short.toInt() and 65535
                    require(sourcePort != 0) { "Invalid UDP source port" }
                    val udp = hybridSocket ?: error("UDP listener could not bind; use TCP fallback")
                    hybridVideoSelfTest()
                    v4RepairSelfTest()
                    hybridDecodeQueueSelfTest()
                    hybridPresentationSelfTest()
                    v41ClockSelfTest()
                    transport = "UDP+FEC"
                    notify("UDP V4 – bounded presentation and RS2 recovery")
                    val peerClosed = AtomicBoolean(false)
                    // TCP remains the control connection and disconnect monitor.
                    val monitor = Thread({
                        try {
                            while (active.get() && !connected.isClosed) {
                                try {
                                    if (input.read() == -1) break
                                } catch (_: SocketTimeoutException) {}
                            }
                        } catch (_: Exception) {} finally {
                            peerClosed.set(true)
                            udp.close()
                        }
                    }, "Velora-udp-control-monitor")
                    monitor.isDaemon = true
                    monitor.start()

                    val queue = HybridDecodeQueue(capacity = 16, maxAgeNs = 250_000_000L, startupGrace = true)
                    val renderer = HybridAsyncRenderer(surface, queue, ::reportSize, decodeSettings,health.accepted)
                    hybridRenderer = renderer
                    val reception = HybridUdpReception(udp, host, sourcePort,
                        active, peerClosed, connectedAt, queue)
                    var lastRequest = System.nanoTime()-750_000_000L
                    var waitingSince=0L
                    var requests = 0L
                    var lastUpdate = 0L

                    // Network statistics are immutable snapshots. No other
                    // thread reads the assembler or touches the decoder.
                    fun updateRx() {
                        val rx = reception.snapshot()
                        val q = queue.snapshot()
                        packets = rx.packets
                        complete = rx.complete
                        keyframes = rx.keyframes
                        if (firstPacketMs < 0 && rx.firstPacketMs >= 0) {
                            firstPacketMs = rx.firstPacketMs
                            android.util.Log.i("VeloraStartup", "First UDP packet: ${firstPacketMs}ms")
                        }
                        if (firstFrameMs < 0 && rx.firstPictureMs >= 0) {
                            firstFrameMs = rx.firstPictureMs
                            android.util.Log.i("VeloraStartup", "First UDP picture: ${firstFrameMs}ms")
                        }
                        if (firstKeyMs < 0 && rx.firstKeyMs >= 0) {
                            firstKeyMs = rx.firstKeyMs
                            android.util.Log.i("VeloraStartup", "First UDP IDR: ${firstKeyMs}ms")
                        }
                        val render = renderer.snapshot()
                        decoding = !q.waitingForKey && render.name.isNotEmpty()
                        val wait = if (q.waitingForKey) " | waiting IDR" else ""
                        hybridSummary = "UDP+FEC V4 | paired VPN | repaired ${rx.repaired} | lost ${rx.expired} | Q ${q.depth}/${queue.capacityNow()}" +
                            " | Qdrop ${q.discarded} | Qpeak ${q.highWater} | Qmax ${q.maxWaitMs}ms | req $requests | resets ${render.resets}$wait"
                        hybridDetail = "Q overruns ${q.overruns} | decoder errors ${q.decoderFailures} | present drops ${render.pacingDrops}" +
                            " | present ${if(render.timedFallback) "immediate (fallback)" else if(decodeSettings.paced) "timed" else "immediate"} | lead ${render.leadMs}ms | warm IDR ${render.warmRecoveries} | hint ${if (render.hint > 0) "${render.hint}Hz" else "-"} | low-latency ${if (render.lowLatency) "on" else "-"}" +
                            " | RTT ${rx.rttMs}ms | deadline ${rx.repairDeadlineMs}ms | NACK ${rx.nackRequests}" // RSP_SMOOTH_RX_V1
                    }

                    try {
                        renderer.start()
                        reception.start()
                        while (active.get() && surface.isValid && !peerClosed.get() && reception.isRunning()) {
                            val error = renderer.snapshot().error
                            if (error != null) throw IllegalStateException(error)
                            Thread.sleep(5)
                            val now = System.nanoTime()
                            if(queue.snapshot().waitingForKey && reception.snapshot().firstPacketMs>=0L) {
                                if(waitingSince==0L)waitingSince=now
                                if(now-waitingSince>=10_000_000L&&now-lastRequest>=250_000_000L) {
                                    if(requestKeyframe.compareAndSet(false,true))requests++
                                    lastRequest=now
                                }
                            } else waitingSince=0L
                            if (now-lastUpdate >= 50_000_000L) {
                                updateRx()
                                lastUpdate = now
                            }
                            report()
                        }
                        val failure = reception.snapshot().error
                        if (failure != null && active.get() && !peerClosed.get())
                            throw IllegalStateException(failure)
                    } finally {
                        reception.close()
                        renderer.close()
                        updateRx()
                    }
                    break
                }
                if (size !in HEADER..buffer.size) throw IllegalArgumentException("Invalid framed packet size: $size")
                if (!readExact(input, buffer, size)) break
                packets++
                if (firstPacketMs < 0) firstPacketMs = stamp("First video packet")
                val frame = reassembler.accept(DatagramPacket(buffer, size))
                if (frame != null) {
                    complete++
                    if (firstFrameMs < 0) firstFrameMs = stamp("First complete picture")
                    if (frame.key) {
                        keyframes++
                        if (firstKeyMs < 0) firstKeyMs = stamp("First IDR picture")
                    }
                    reportSize(frame.width,frame.height)
                    decoding = decoder.offer(frame)
                }
                report()
            }
            if (active.get()) {
                repeat(10) { decoder.drain(); Thread.sleep(10) }
                report(true)
                if(connectedAt!=0L && firstOutputMs<0) throw IllegalStateException("Host closed without decoded output; frames=$complete")
                throw IllegalStateException("Host connection closed; frames=$complete, IDR=$keyframes")
            }
        } catch (e: Exception) {
            if (active.get()) {
                failure="$transport receiver error: ${e.message ?: e.javaClass.simpleName}"
                notify(failure!!)
            }
        } finally {
            active.set(false)
            try { peer?.close() } catch (_: Exception) {}
            try { outgoing?.join(250) } catch (_: InterruptedException) {}
            try { listener?.close() } catch (_: Exception) {}
            connection = null
            server = null
            hybridSocket?.close()
            socket = null
            decoder.close()
            finished(failure)
        }
    }

    private fun run() {
        if (useTcp) runTcp()
        else finished("Unpaired raw UDP is disabled. Use paired TCP or hybrid UDP.")
    }
}

// RSP_PRODUCT_UI_V1: responsive client dashboard and session controls.
private val UI_BG = 0xFF0E141D.toInt()
private val UI_CARD = 0xFF17202D.toInt()
private val UI_EDGE = 0xFF314050.toInt()
private val UI_TEXT = 0xFFE8F0F8.toInt()
private val UI_MUTED = 0xFFA7B7CA.toInt()
private val UI_ACCENT = 0xFF5CDDC5.toInt()
private val UI_WARN = 0xFFFFBB6F.toInt()

private data class PcProfile(val name: String,val ip: String,val tcp:Boolean=true,
    val audio:Boolean=true,val desktop:Boolean=false,val port:Int=47990)
private fun validPcAddress(raw:String): Boolean {
    val o=raw.trim().split('.').map { it.toIntOrNull() }
    if(o.size!=4 || o.any{it==null || it !in 0..255})return false
    return true
}
private fun decodeProfiles(json:String): MutableList<PcProfile> {
    val items=mutableListOf<PcProfile>()
    try {
        val array=org.json.JSONArray(json)
        for(i in 0 until minOf(array.length(),32)){
            val entry=array.optJSONObject(i) ?: continue
            val name=entry.optString("name").trim().take(64)
            val ip=entry.optString("ip").trim()
            if(name.isNotBlank() && validPcAddress(ip))
                items.add(PcProfile(name,ip,entry.optBoolean("tcp",true),
                    entry.optBoolean("audio",true),entry.optBoolean("desktop",false),entry.optInt("port",47990).coerceIn(1025,65533)))
        }
    } catch (_: org.json.JSONException) { /* a corrupt profile file must not block streaming */ }
    return items
}
internal fun productUiProfileSelfTest() {
    val profiles=listOf(PcProfile("Main PC","100.64.1.2",true,false,true),PcProfile("Laptop","192.168.1.2"))
    check(decodeProfiles(encodeProfiles(profiles))==profiles)
    check(decodeProfiles("invalid").isEmpty())
    check(!validPcAddress("not-an-ip"))
}
private fun encodeProfiles(items: List<PcProfile>): String {
    val array=org.json.JSONArray()
    for(p in items.take(32))array.put(org.json.JSONObject().put("name",p.name).put("ip",p.ip)
        .put("tcp",p.tcp).put("audio",p.audio).put("desktop",p.desktop).put("port",p.port))
    return array.toString()
}

private class PreviewSurface(context: Context) : SurfaceView(context) {
    private var aspect = 16.0 / 9.0
    var stretch = false
        set(value) { if(field!=value){ field=value; requestLayout() } }
    fun imageSize(w:Int,h:Int) {
        if (w>0 && h>0) {
            val ratio=w.toDouble()/h
            if(kotlin.math.abs(aspect-ratio)>0.001){aspect=ratio;requestLayout()}
        }
    }
    override fun onMeasure(widthMeasureSpec: Int,heightMeasureSpec: Int) {
        val aw=MeasureSpec.getSize(widthMeasureSpec)
        val ah=MeasureSpec.getSize(heightMeasureSpec)
        if(stretch){setMeasuredDimension(aw,ah);return}
        val w=minOf(aw,(ah*aspect).toInt())
        val h=minOf(ah,(w/aspect).toInt())
        setMeasuredDimension(w.coerceAtLeast(1),h.coerceAtLeast(1))
    }
}

class StreamActivity : Activity(), SurfaceHolder.Callback {
    // RSP_FULLSCREEN_INPUT_V1
    private lateinit var preview: PreviewSurface
    private lateinit var rootPanel: LinearLayout
    private lateinit var homePanel: android.widget.ScrollView
    private lateinit var homeBody: LinearLayout
    private lateinit var homeLeft: LinearLayout
    private lateinit var homeRight: LinearLayout
    private lateinit var profileList: LinearLayout
    private lateinit var profileName: EditText
    private lateinit var toolbar: LinearLayout
    private lateinit var menuButton: Button
    private lateinit var stretchMode: CheckBox
    private lateinit var statsMode: CheckBox
    private val profiles=mutableListOf<PcProfile>()
    private var selectedProfile:Int?=null
    private var videoPort=47990
    private var protectClientScreen=false
    private var startFullscreen=true
    private var overlayButton=true
    private var decodeSettings=DecodeSettings()
    private var audioBuffer=60
    private var volume=100
    private var gamepadEnabled=true
    private var padDeadzone=0
    private var invertLeft=false
    private var invertRight=false
    private var padMap=StreamingGamepad.PAD_FLAGS.copyOf()
    private var directTouch=false
    private var mouseSpeed=100
    private var invertScroll=false
    private var keyboardEnabled=true
    private var mouseEnabled=true
    private var shortcuts=true
    private val hotkeys=intArrayOf(android.view.KeyEvent.KEYCODE_M,android.view.KeyEvent.KEYCODE_D,android.view.KeyEvent.KEYCODE_W,android.view.KeyEvent.KEYCODE_I)
    private val consumedKeys=mutableSetOf<Int>()
    private var testingPad=false
    private var warnings=true
    private var localInputAllowed=true
    private var sessionLabel=""
    private var lastAudioLabel="Audio: ready"
    private lateinit var statsOverlay: TextView
    private lateinit var desktopMode: CheckBox
    private val desktopInput = RemoteDesktopInput()
    private var fullscreen = false
    private var showStats = true
    private lateinit var address: EditText
    private lateinit var status: TextView
    private lateinit var button: Button
    private lateinit var tcpMode: CheckBox
    private var receiver: VideoReceiver? = null
    private var capabilityProbe:CapabilityProbe?=null
    private var lastSessionDiagnostic="No session yet."
    private var lastSessionFailure=""
    private var retrying=false
    private var autoRecovery=false
    // RSP_AUDIO_V1
    private var audioReceiver: StreamAudioReceiver? = null
    private lateinit var audioMode: CheckBox
    private lateinit var audioStatus: TextView
    private val gamepad = StreamingGamepad()
    // RSP_HOTPLUG_V1: respond to device changes in the existing session.
    private var inputManager: android.hardware.input.InputManager? = null
    private val deviceListener = object : android.hardware.input.InputManager.InputDeviceListener {
        override fun onInputDeviceAdded(deviceId: Int) {
            gamepad.refreshDevices()
            android.util.Log.i("VeloraHotplug", "Input device added: $deviceId")
        }
        override fun onInputDeviceRemoved(deviceId: Int) {
            gamepad.refreshDevices(deviceId)
            desktopInput.releaseAll()
            android.util.Log.i("VeloraHotplug", "Input device removed: $deviceId")
        }
        override fun onInputDeviceChanged(deviceId: Int) {
            gamepad.deviceChanged(deviceId)
        }
    }

    override fun onStart() {
        super.onStart()
        inputManager = getSystemService(INPUT_SERVICE) as? android.hardware.input.InputManager
        inputManager?.registerInputDeviceListener(deviceListener,
            android.os.Handler(android.os.Looper.getMainLooper()))
        gamepad.refreshDevices()
    }

    override fun onConfigurationChanged(newConfig: android.content.res.Configuration) {
        super.onConfigurationChanged(newConfig)
        gamepad.refreshDevices()
        if (::preview.isInitialized) preview.requestLayout()
        if (::homeBody.isInitialized) configureHomeColumns()
        android.util.Log.i("VeloraHotplug", "Input configuration changed; retaining stream")
    }

    override fun dispatchKeyEvent(event: android.view.KeyEvent): Boolean {
        if(testingPad && gamepad.key(event))return true
        if(event.action==android.view.KeyEvent.ACTION_UP && consumedKeys.remove(event.keyCode))return true
        if (hasWindowFocus() && receiver != null && tcpMode.isChecked) {
            if(shortcuts && event.isCtrlPressed && event.isShiftPressed && event.isFromSource(android.view.InputDevice.SOURCE_KEYBOARD) && event.action==android.view.KeyEvent.ACTION_DOWN){
                val index=hotkeys.indexOf(event.keyCode)
                if(index>=0){if(consumedKeys.add(event.keyCode)){desktopInput.releaseAll();when(index){
                    0->openSessionMenu()
                    1->stopReceiver()
                    2->setFullscreen(!fullscreen)
                    3->{localInputAllowed=!localInputAllowed}
                }};return true}
            }
            if (gamepad.key(event)) return true
            if (keyboardEnabled && localInputAllowed && desktopInput.key(event)) return true
        }
        return super.dispatchKeyEvent(event)
    }

    override fun onGenericMotionEvent(event: android.view.MotionEvent): Boolean {
        if ((testingPad || (hasWindowFocus() && receiver != null && tcpMode.isChecked)) && gamepad.motion(event)) return true
        return super.onGenericMotionEvent(event)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus) {
            gamepad.neutralize()
            desktopInput.releaseAll()
        } else {
            gamepad.refreshDevices()
            if (fullscreen) immersive(true)
        }
    }

    private fun rounded(color:Int, radius:Int=12,border:Boolean=false): android.graphics.drawable.GradientDrawable =
        android.graphics.drawable.GradientDrawable().apply {
            setColor(color);cornerRadius=dp(radius).toFloat()
            if(border)setStroke(dp(1),UI_EDGE)
        }

    private fun label(value:String,size:Float=14f,color:Int=UI_TEXT,bold:Boolean=false): TextView =
        TextView(this).apply {
            text=value;textSize=size;setTextColor(color)
            if(bold)setTypeface(null,android.graphics.Typeface.BOLD)
        }
    private fun row():LinearLayout=LinearLayout(this).apply {
        orientation=LinearLayout.HORIZONTAL;gravity=Gravity.CENTER_VERTICAL
    }
    private fun column():LinearLayout=LinearLayout(this).apply {orientation=LinearLayout.VERTICAL}
    private fun action(value:String,primary:Boolean=false,fn:()->Unit):Button=Button(this).apply {
        text=value;isAllCaps=false;textSize=14f;minHeight=dp(44);minimumHeight=dp(44)
        background=rounded(if(primary) UI_ACCENT else 0xFF263747.toInt(),10)
        setTextColor(if(primary) UI_BG else UI_TEXT);setPadding(dp(12),dp(7),dp(12),dp(7))
        setOnClickListener{fn()}
    }
    private fun edit(hintValue:String,value:String):EditText=EditText(this).apply{
        hint=hintValue;setText(value);setSingleLine(true);textSize=16f
        setTextColor(UI_TEXT);setHintTextColor(UI_MUTED);background=rounded(UI_BG,9,true)
        setPadding(dp(14),dp(12),dp(14),dp(12))
    }
    private fun card(parent:LinearLayout,title:String):LinearLayout=column().also{card->
        card.background=rounded(UI_CARD,15,true);card.setPadding(dp(16),dp(13),dp(16),dp(15))
        val params=LinearLayout.LayoutParams(-1,-2).apply{bottomMargin=dp(12)}
        parent.addView(card,params)
        card.addView(label(title,18f,UI_TEXT,true),LinearLayout.LayoutParams(-1,-2).apply{bottomMargin=dp(9)})
    }
    private fun addGap(parent:LinearLayout,h:Int){parent.addView(View(this),LinearLayout.LayoutParams(1,dp(h)))}
    private fun check(value:String,checked:Boolean):CheckBox=CheckBox(this).apply{
        text=value;isChecked=checked;setTextColor(UI_TEXT);textSize=14f
        buttonTintList=android.content.res.ColorStateList.valueOf(UI_ACCENT)
    }
    private fun savePrefs() {
        getPreferences(MODE_PRIVATE).edit().putBoolean("autoRecovery",autoRecovery).apply()
        getPreferences(MODE_PRIVATE).edit().putString("host",address.text.toString().trim())
            .putString("pc_name",profileName.text.toString().trim())
            .putBoolean("tcp",tcpMode.isChecked).putBoolean("audio",audioMode.isChecked)
            .putBoolean("desktop",desktopMode.isChecked).putBoolean("show_stats",showStats)
            .putBoolean("stretch",stretchMode.isChecked)
            .putInt("video_port",videoPort).putBoolean("start_fullscreen",startFullscreen).putBoolean("session_overlay",overlayButton).putBoolean("protect_client_screen",protectClientScreen)
            .putString("decoder",decodeSettings.decoder).putBoolean("decode_low",decodeSettings.lowLatency)
            .putBoolean("pace",decodeSettings.paced).putBoolean("refresh_hint",decodeSettings.refreshHint)
            .putInt("audio_buffer",audioBuffer).putInt("audio_volume",volume)
            .putBoolean("pad_enabled",gamepadEnabled).putInt("pad_deadzone",padDeadzone)
            .putBoolean("pad_left",invertLeft).putBoolean("pad_right",invertRight).putString("pad_map",padMap.joinToString(","))
            .putBoolean("direct_touch",directTouch).putInt("mouse_speed",mouseSpeed).putBoolean("invert_scroll",invertScroll)
            .putBoolean("keyboard_enabled",keyboardEnabled).putBoolean("mouse_enabled",mouseEnabled)
            .putBoolean("shortcuts",shortcuts).putString("hotkeys",hotkeys.joinToString(",")).putBoolean("warnings",warnings).apply()
    }
    private fun saveProfiles(){getPreferences(MODE_PRIVATE).edit().putString("saved_pcs_v1",encodeProfiles(profiles)).apply()}
    private fun redrawProfiles(){
        profileList.removeAllViews()
        if(profiles.isEmpty())profileList.addView(label("No saved computers yet.",14f,UI_MUTED))
        profiles.forEachIndexed{index,p->
            val line=row().apply {
                background=rounded(if(selectedProfile==index) 0xFF203E43.toInt() else UI_BG,10,true)
                setPadding(dp(10),dp(8),dp(10),dp(8))
            }
            val details=column()
            details.addView(label(p.name,16f,UI_TEXT,true))
            details.addView(label(p.ip+":"+p.port,13f,UI_MUTED))
            line.addView(details,LinearLayout.LayoutParams(0,-2,1f))
            line.addView(action(if(selectedProfile==index)"Selected" else "Use"){selectProfile(index)})
            profileList.addView(line,LinearLayout.LayoutParams(-1,-2).apply{bottomMargin=dp(7)})
        }
    }
    private fun selectProfile(index:Int){
        if(receiver!=null)return
        val p=profiles.getOrNull(index)?:return
        selectedProfile=index
        profileName.setText(p.name);address.setText(p.ip)
        videoPort=p.port;tcpMode.isChecked=true;audioMode.isChecked=p.audio;desktopMode.isChecked=p.desktop
        updateConnectionOptions()
        savePrefs()
        redrawProfiles()
        status.text="Selected ${p.name}."
    }
    private fun saveProfile(){
        val ip=address.text.toString().trim()
        val name=profileName.text.toString().trim().take(64)
        if(name.isBlank()||!validPcAddress(ip)){status.text="Enter a computer name and valid IPv4 address.";return}
        val p=PcProfile(name,ip,tcpMode.isChecked,audioMode.isChecked,desktopMode.isChecked,videoPort)
        val index=selectedProfile ?: profiles.indexOfFirst{it.name.equals(name,true)}.takeIf{it>=0}
        if(index!=null)profiles[index]=p
        else if(profiles.size<32){profiles.add(p);selectedProfile=profiles.lastIndex}
        else {status.text="You can store up to 32 computers.";return}
        selectedProfile=index?:selectedProfile
        saveProfiles();savePrefs();redrawProfiles();status.text="Saved ${p.name}."
    }
    private fun removeProfile(){
        val index=selectedProfile?:return
        val p=profiles.getOrNull(index)?:return
        android.app.AlertDialog.Builder(this).setTitle("Remove ${p.name}?")
            .setMessage("This removes only the saved address and settings.")
            .setNegativeButton("Cancel",null).setPositiveButton("Remove"){_,_->
                if(profiles.getOrNull(index)==p){profiles.removeAt(index);selectedProfile=null;saveProfiles();redrawProfiles()}
            }.show()
    }
    private fun configureHomeColumns() {
        val wide=resources.configuration.screenWidthDp>=700
        homeBody.orientation=if(wide)LinearLayout.HORIZONTAL else LinearLayout.VERTICAL
        if(wide){
            homeLeft.layoutParams=LinearLayout.LayoutParams(0,-2,1f).apply{rightMargin=dp(12)}
            homeRight.layoutParams=LinearLayout.LayoutParams(0,-2,1f)
        }else{
            homeLeft.layoutParams=LinearLayout.LayoutParams(-1,-2)
            homeRight.layoutParams=LinearLayout.LayoutParams(-1,-2)
        }
    }
    private fun updateConnectionOptions(){
        val ready=receiver==null
        tcpMode.isEnabled=false
        audioMode.isEnabled=ready&&tcpMode.isChecked
        desktopMode.isEnabled=ready&&tcpMode.isChecked
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (android.os.Build.VERSION.SDK_INT >= 33) {
            onBackInvokedDispatcher.registerOnBackInvokedCallback(
                android.window.OnBackInvokedDispatcher.PRIORITY_DEFAULT
            ) { handleSessionBack() }
        }
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        window.statusBarColor=UI_BG
        window.navigationBarColor=UI_BG
        val prefs=getPreferences(MODE_PRIVATE)
        // Migrate V4's two unstable defaults once; leave all other preferences intact.
        if(!prefs.getBoolean("presentation_v41_migrated",false)){
            prefs.edit().putBoolean("pace",false).putBoolean("autoRecovery",false)
                .putBoolean("presentation_v41_migrated",true).apply()
        }
        autoRecovery=prefs.getBoolean("autoRecovery",false)
        profiles.addAll(decodeProfiles(prefs.getString("saved_pcs_v1","[]")?:"[]"))
        showStats=prefs.getBoolean("show_stats",true)
        videoPort=prefs.getInt("video_port",47990).coerceIn(1025,65533)
        protectClientScreen=prefs.getBoolean("protect_client_screen",false)
        startFullscreen=prefs.getBoolean("start_fullscreen",true);overlayButton=prefs.getBoolean("session_overlay",true)
        decodeSettings=DecodeSettings((prefs.getString("decoder","auto")?:"auto").takeIf{it in listOf("auto","hardware","software")}?:"auto",
            prefs.getBoolean("decode_low",true),prefs.getBoolean("pace",false),prefs.getBoolean("refresh_hint",true))
        audioBuffer=prefs.getInt("audio_buffer",60).coerceIn(20,200);volume=prefs.getInt("audio_volume",100).coerceIn(0,100)
        gamepadEnabled=prefs.getBoolean("pad_enabled",true);padDeadzone=prefs.getInt("pad_deadzone",0).coerceIn(0,35)
        invertLeft=prefs.getBoolean("pad_left",false);invertRight=prefs.getBoolean("pad_right",false)
        val storedMap=prefs.getString("pad_map","")!!.split(",").mapNotNull{it.toIntOrNull()}.toIntArray()
        if(storedMap.size==padMap.size&&storedMap.all{it==0||it in StreamingGamepad.PAD_FLAGS})padMap=storedMap
        directTouch=prefs.getBoolean("direct_touch",false);mouseSpeed=prefs.getInt("mouse_speed",100).coerceIn(25,250)
        invertScroll=prefs.getBoolean("invert_scroll",false);keyboardEnabled=prefs.getBoolean("keyboard_enabled",true);mouseEnabled=prefs.getBoolean("mouse_enabled",true)
        shortcuts=prefs.getBoolean("shortcuts",true);warnings=prefs.getBoolean("warnings",true)
        val storedKeys=prefs.getString("hotkeys","")!!.split(",").mapNotNull{it.toIntOrNull()}
        if(storedKeys.size==4 && storedKeys.distinct().size==4 && storedKeys.all{it in android.view.KeyEvent.KEYCODE_A..android.view.KeyEvent.KEYCODE_Z})storedKeys.forEachIndexed{i,v->hotkeys[i]=v}
        applyInputPrefs()
        val root=column().apply{setBackgroundColor(UI_BG)}
        rootPanel=root
        root.setOnApplyWindowInsetsListener { v,insets->
            if(fullscreen)v.setPadding(0,0,0,0)
            else if(Build.VERSION.SDK_INT>=30){
                val bars=insets.getInsets(android.view.WindowInsets.Type.systemBars())
                v.setPadding(bars.left,bars.top,bars.right,bars.bottom)
            }
            insets
        }
        val area=FrameLayout(this).apply{setBackgroundColor(Color.BLACK)}
        preview=PreviewSurface(this)
        preview.stretch=prefs.getBoolean("stretch",false)
        preview.holder.addCallback(this)
        preview.setOnTouchListener{v,e->receiver!=null&&mouseEnabled&&localInputAllowed&&desktopInput.touch(e,v)}
        preview.setOnHoverListener{v,e->receiver!=null&&mouseEnabled&&localInputAllowed&&desktopInput.mouse(e,v)}
        preview.setOnGenericMotionListener{v,e->receiver!=null&&mouseEnabled&&localInputAllowed&&desktopInput.mouse(e,v)}
        // Keep one SurfaceView attached behind the home panel. No decoder/surface
        // recreation occurs when opening the session menu or switching display fit.
        area.addView(preview,FrameLayout.LayoutParams(-2,-2,Gravity.CENTER))
        statsOverlay=label("",12f,UI_TEXT).apply{
            background=rounded(0xDC142129.toInt(),9)
            setPadding(dp(10),dp(7),dp(10),dp(7));maxWidth=dp(640)
            visibility=View.GONE
        }
        area.addView(statsOverlay,FrameLayout.LayoutParams(-2,-2,Gravity.TOP or Gravity.LEFT).apply{
            leftMargin=dp(8);topMargin=dp(8);rightMargin=dp(110)
        })
        toolbar=row().apply{visibility=View.GONE}
        menuButton=action("Session ⋯"){openSessionMenu()}.apply {textSize=13f}
        toolbar.addView(menuButton)
        area.addView(toolbar,FrameLayout.LayoutParams(-2,-2,Gravity.TOP or Gravity.RIGHT).apply{
            topMargin=dp(8);rightMargin=dp(8)
        })

        // Full-width scrollable dashboard: remains usable on portrait or landscape.
        val home=android.widget.ScrollView(this).apply{isFillViewport=true;setBackgroundColor(UI_BG)}
        homePanel=home
        val content=column().apply{setPadding(dp(20),dp(18),dp(20),dp(20))}
        home.addView(content,FrameLayout.LayoutParams(-1,-2))
        val header=row()
        val brand=column()
        brand.addView(label("Velora",27f,UI_TEXT,true))
        brand.addView(label("Android client",14f,UI_MUTED))
        header.addView(brand,LinearLayout.LayoutParams(0,-2,1f))
        header.addView(label("● READY",12f,UI_ACCENT,true))
        content.addView(header);addGap(content,18)
        homeBody=column();homeLeft=column();homeRight=column()
        homeBody.addView(homeLeft);homeBody.addView(homeRight);content.addView(homeBody)
        configureHomeColumns()

        val computers=card(homeLeft,"Computers")
        profileList=column();computers.addView(profileList)
        val buttons=row()
        buttons.addView(action("+ Add PC"){
            selectedProfile=null;profileName.setText("");address.setText("");redrawProfiles()
            profileName.requestFocus()
        },LinearLayout.LayoutParams(0,-2,1f).apply{rightMargin=dp(7)})
        buttons.addView(action("Remove selected"){removeProfile()},LinearLayout.LayoutParams(0,-2,1f))
        computers.addView(buttons)

        val conn=card(homeLeft,"Connect")
        profileName=edit("Computer name",prefs.getString("pc_name","My PC")?:"My PC")
        profileName.filters=arrayOf(android.text.InputFilter.LengthFilter(64))
        address=edit("Windows IPv4 / Tailscale IP",prefs.getString("host","")?:"")
        address.inputType=android.text.InputType.TYPE_CLASS_TEXT or android.text.InputType.TYPE_TEXT_VARIATION_URI
        address.filters=arrayOf(android.text.InputFilter.LengthFilter(45))
        conn.addView(label("Computer name",13f,UI_MUTED));conn.addView(profileName)
        addGap(conn,7)
        conn.addView(label("Windows address",13f,UI_MUTED));conn.addView(address)
        addGap(conn,10)
        button=action("Start receiving",true){if(receiver==null && capabilityProbe==null)startReceiver()else stopReceiver()}
        conn.addView(button,LinearLayout.LayoutParams(-1,dp(50)))
        addGap(conn,7)
        conn.addView(action("Save computer"){saveProfile()})
        conn.addView(action("Pair with Windows"){showPairing()})
        conn.addView(label("Verified Tailscale VPN required • encrypted TCP and UDP",12f,UI_MUTED))
        status=label("Start receiving here, then start the Windows host.",14f,UI_ACCENT)
        addGap(conn,8);conn.addView(status)

        val settings=card(homeRight,"Stream preferences")
        tcpMode=check("TCP control connection (required)",true).apply{isEnabled=false}
        audioMode=check("Desktop audio",prefs.getBoolean("audio",true))
        desktopMode=check("Keyboard & mouse",prefs.getBoolean("desktop",false))
        statsMode=check("Show performance statistics",showStats)
        stretchMode=check("Stretch video to fill screen",prefs.getBoolean("stretch",false))
        settings.addView(tcpMode)
        settings.addView(label("Keep enabled for TCP or hybrid UDP video, audio and input.",12f,UI_MUTED))
        settings.addView(audioMode);settings.addView(desktopMode)
        settings.addView(statsMode);settings.addView(stretchMode)
        settings.addView(label("Resolution, FPS and bitrate are selected on Windows.",12f,UI_MUTED))
        settings.addView(action("All settings",true){openSettings()})
        settings.addView(action("Copy last session diagnostics"){
            val clipboard=getSystemService(Context.CLIPBOARD_SERVICE) as android.content.ClipboardManager
            clipboard.setPrimaryClip(android.content.ClipData.newPlainText("Velora diagnostics",lastSessionDiagnostic+if(lastSessionFailure.isNotEmpty()&&lastSessionFailure!=lastSessionDiagnostic)"\nLast failure: $lastSessionFailure" else ""))
            android.widget.Toast.makeText(this,"Diagnostics copied",android.widget.Toast.LENGTH_SHORT).show()
        })
        audioStatus=label("Audio: ready",12f,UI_MUTED)
        settings.addView(audioStatus)
        settings.addView(action("Controller / legacy tools") {
            if (receiver==null) {
                val target=android.content.Intent().setClassName(this,
                    (javaClass.`package`?.name ?: packageName)+".MainActivity")
                try { startActivity(target) }
                catch (_: Exception) { status.text="Controller test activity not available." }
            }
        })
        tcpMode.setOnCheckedChangeListener{_,_->updateConnectionOptions();if(receiver==null)savePrefs()}
        audioMode.setOnCheckedChangeListener{_,_->if(receiver==null)savePrefs()}
        desktopMode.setOnCheckedChangeListener{_,_->if(receiver==null)savePrefs()}
        statsMode.setOnCheckedChangeListener{_,isChecked->showStats=isChecked;updateOverlay();savePrefs()}
        stretchMode.setOnCheckedChangeListener{_,isChecked->preview.stretch=isChecked;savePrefs()}
        selectedProfile=profiles.indexOfFirst{it.ip==address.text.toString()&&it.name==profileName.text.toString()}.takeIf{it>=0}
        redrawProfiles();updateConnectionOptions()
        area.addView(home,FrameLayout.LayoutParams(-1,-1))
        root.addView(area,LinearLayout.LayoutParams(-1,0,1f))
        setContentView(root);root.requestApplyInsets()
    }

    // RSP_SETTINGS_V2: settings pages keep the computers dashboard uncluttered.
    private fun applyInputPrefs(){
        gamepad.settings(gamepadEnabled,padDeadzone,invertLeft,invertRight,padMap)
        desktopInput.selectTouch(directTouch);desktopInput.sensitivity=mouseSpeed/100f;desktopInput.invertScroll=invertScroll
    }
    private fun openSettings(){
        if(receiver!=null)return
        val categories=arrayOf("Client & display","Video decoding","Network","Audio","Keyboard & mouse","Gamepad","Hotkeys","Advanced")
        android.app.AlertDialog.Builder(this).setTitle("Velora settings").setItems(categories){_,index->settingsPage(index)}.setNegativeButton("Close",null).show()
    }
    private fun settingsPage(index:Int){
        val keys=arrayOf("Client & display","Video decoding","Network","Audio","Keyboard & mouse","Gamepad","Hotkeys","Advanced")
        val body=column().apply{setPadding(dp(18),dp(8),dp(18),dp(18));setBackgroundColor(UI_BG)}
        val scroll=android.widget.ScrollView(this).apply{addView(body)}
        fun note(value:String){body.addView(label(value,13f,UI_MUTED));addGap(body,8)}
        fun toggle(name:String,state:Boolean,change:(Boolean)->Unit){
            val c=check(name,state);body.addView(c);c.setOnCheckedChangeListener{_,v->change(v);savePrefs()}
        }
        fun choices(name:String,values:Array<String>,initial:Int,change:(Int)->Unit){
            body.addView(label(name,14f,UI_TEXT,true))
            val spinner=android.widget.Spinner(this)
            val adapter=object:android.widget.ArrayAdapter<String>(this,android.R.layout.simple_spinner_item,values){
                override fun getView(position:Int,convertView:View?,parent:android.view.ViewGroup):View =
                    super.getView(position,convertView,parent).also{(it as? TextView)?.setTextColor(UI_TEXT)}
            }
            adapter.setDropDownViewResource(android.R.layout.simple_spinner_dropdown_item)
            spinner.adapter=adapter;spinner.setSelection(initial.coerceIn(0,values.lastIndex))
            spinner.onItemSelectedListener=object:android.widget.AdapterView.OnItemSelectedListener{
                override fun onNothingSelected(parent:android.widget.AdapterView<*>?){}
                override fun onItemSelected(parent:android.widget.AdapterView<*>?,view:View?,position:Int,id:Long){change(position);savePrefs()}
            }
            body.addView(spinner);addGap(body,8)
        }
        fun range(name:String,min:Int,max:Int,value:Int,suffix:String,change:(Int)->Unit){
            val t=label("$name: $value$suffix",14f,UI_TEXT,true);body.addView(t)
            val bar=android.widget.SeekBar(this);bar.max=max-min;bar.progress=value.coerceIn(min,max)-min
            bar.setOnSeekBarChangeListener(object:android.widget.SeekBar.OnSeekBarChangeListener{
                override fun onStartTrackingTouch(s:android.widget.SeekBar?){}
                override fun onStopTrackingTouch(s:android.widget.SeekBar?){savePrefs()}
                override fun onProgressChanged(s:android.widget.SeekBar?,progress:Int,fromUser:Boolean){
                    if(fromUser){val n=progress+min;t.text="$name: $n$suffix";change(n)}
                }
            })
            body.addView(bar)
        }
        when(index){
            0->{
                toggle("Start in fullscreen",startFullscreen){startFullscreen=it}
                toggle("Protect streamed screen from screenshots",protectClientScreen){protectClientScreen=it}
                note("Client-side screenshot privacy; does not hide the Windows monitor.")
                toggle("Show session menu button",overlayButton){overlayButton=it}
                note("Back reopens the menu if the button is hidden.")
                toggle("Performance statistics",showStats){showStats=it;statsMode.isChecked=it}
                toggle("Highlight reported errors in overlay",warnings){warnings=it}
                toggle("Stretch picture (off = fit)",preview.stretch){stretchMode.isChecked=it}
            }
            1->{
                val modes=arrayOf("auto","hardware","software")
                choices("H.264 decoder",arrayOf("Automatic (prefer hardware)","Prefer hardware","Prefer software"),modes.indexOf(decodeSettings.decoder)){
                    decodeSettings=decodeSettings.copy(decoder=modes[it])
                }
                toggle("Request low latency decoder mode",decodeSettings.lowLatency){decodeSettings=decodeSettings.copy(lowLatency=it)}
                choices("UDP presentation mode",arrayOf("Immediate output (recommended)","Timed output (experimental)"),if(decodeSettings.paced)1 else 0){decodeSettings=decodeSettings.copy(paced=it==1)}
                toggle("Hint display refresh to match UDP stream",decodeSettings.refreshHint){decodeSettings=decodeSettings.copy(refreshHint=it)}
                note("Immediate output releases frames as soon as they are decoded. Experimental timed output uses short scheduled releases and switches to immediate after repeated scheduling drops.")
                note("Rendering backend: native Android MediaCodec → Surface. OpenGL ES and Vulkan would be alternate GPU composition paths, not video codecs; neither is implemented as a separate renderer.")
                note("4K and high FPS depend on the phone decoder. HEVC is not supported by the current host.")
            }
            2->{
                note("Secure mode: video, audio and input travel through Tailscale's WireGuard VPN. Both TCP and UDP use the VPN; direct LAN without Tailscale is blocked.")
                body.addView(action("Pair with Windows"){showPairing()})
                body.addView(action("Forget pairing key"){
                    val host=SecurePairing.parseHost(address.text.toString())
                    if(host==null){status.text="Enter a Tailscale PC address first."}
                    else if(receiver!=null||capabilityProbe!=null){status.text="Stop the stream first."}
                    else android.app.AlertDialog.Builder(this).setTitle("Revoke pairing").setMessage("Remove the key for this PC? You will need to pair again.")
                        .setPositiveButton("Forget"){_,_->runCatching{SecurePairing.forget(this,host)}.onSuccess{status.text="Pairing removed."}.onFailure{status.text="Could not forget pairing."}}.setNegativeButton("Cancel",null).show()
                })
                note("TCP control stays enabled for both transports. Choose TCP or hybrid UDP video on Windows.")
                toggle("Automatic TCP recovery (requested quality)",autoRecovery){autoRecovery=it}
                val field=edit("1025–65533",videoPort.toString()).apply{inputType=android.text.InputType.TYPE_CLASS_NUMBER;filters=arrayOf(android.text.InputFilter.LengthFilter(5))}
                body.addView(label("Video/control port",14f,UI_TEXT,true));body.addView(field)
                val current=label("Port "+videoPort+"; audio "+(videoPort+1),13f,UI_MUTED);body.addView(current)
                body.addView(action("Apply port"){val n=field.text.toString().toIntOrNull()
                    if(n!=null&&n in 1025..65533){videoPort=n;current.text="Port "+n+"; audio "+(n+1);savePrefs()}else current.text="Enter a port between 1025 and 65533."
                })
                note("Match the Windows receiver port. Save the computer to retain its port. Host chooses TCP or hybrid UDP.")
            }
            3->{
                toggle("Play Windows audio",audioMode.isChecked){audioMode.isChecked=it}
                val buffers=listOf(40,60,100,160,200)
                choices("Requested playback buffer",arrayOf("40 ms","60 ms","100 ms","160 ms","200 ms"),buffers.indexOf(audioBuffer).coerceAtLeast(0)){audioBuffer=buffers[it]}
                range("Playback volume",0,100,volume,"%"){volume=it}
                note("The device's minimum buffer may override small requests. Windows chooses Opus or PCM.")
            }
            4->{
                toggle("Enable desktop input",desktopMode.isChecked){desktopMode.isChecked=it}
                toggle("Forward hardware keyboard",keyboardEnabled){keyboardEnabled=it;desktopInput.releaseAll()}
                toggle("Forward mouse and touch",mouseEnabled){mouseEnabled=it;desktopInput.releaseAll()}
                choices("Touch mode",arrayOf("Trackpad","Direct touch"),if(directTouch)1 else 0){directTouch=it==1;applyInputPrefs()}
                range("Trackpad sensitivity",25,250,mouseSpeed,"%"){mouseSpeed=it;desktopInput.sensitivity=it/100f}
                toggle("Reverse scroll",invertScroll){invertScroll=it;desktopInput.invertScroll=it}
                note("Windows must explicitly allow keyboard and mouse. Android system shortcuts cannot always be intercepted.")
            }
            5->{
                toggle("Forward controller",gamepadEnabled){gamepadEnabled=it;applyInputPrefs()}
                range("Minimum stick deadzone",0,35,padDeadzone,"%"){padDeadzone=it;applyInputPrefs()}
                toggle("Invert left vertical stick",invertLeft){invertLeft=it;applyInputPrefs()}
                toggle("Invert right vertical stick",invertRight){invertRight=it;applyInputPrefs()}
                note("Mappings apply to the first connected controller. Windows receives a virtual Xbox 360 pad.")
                body.addView(action("Test raw controller"){showPadTest()})
                body.addView(action("Map buttons / unmap"){showMappings()})
            }
            6->{
                toggle("Enable Ctrl + Shift shortcuts",shortcuts){shortcuts=it}
                val names=arrayOf("Session menu","Disconnect","Toggle fullscreen","Detach / attach desktop input")
                names.forEachIndexed{i,n->
                    lateinit var keyButton:Button
                    fun caption()=n+": Ctrl+Shift+"+('A'+(hotkeys[i]-android.view.KeyEvent.KEYCODE_A))
                    keyButton=action(caption()){
                        val available=(android.view.KeyEvent.KEYCODE_A..android.view.KeyEvent.KEYCODE_Z).filter{it==hotkeys[i]||it !in hotkeys}
                        android.app.AlertDialog.Builder(this).setTitle(n)
                            .setItems(available.map{("Ctrl+Shift+"+('A'+(it-android.view.KeyEvent.KEYCODE_A)))}.toTypedArray()){_,pick->
                                hotkeys[i]=available[pick];keyButton.text=caption();savePrefs()
                            }.setNegativeButton("Cancel",null).show()
                    }
                    body.addView(keyButton)
                }
                note("Shortcuts take effect in the streaming activity. Android may reserve certain chords.")
            }
            7->{
                note("Active pipeline: H.264 via MediaCodec + Surface, TCP or hybrid UDP with FEC, Opus or PCM, one Xbox controller.")
                note("Not implemented yet: HEVC/AV1, simultaneous displays, virtual-display privacy, pen input, microphone passthrough, rumble, multiple controllers and standalone encrypted direct LAN without Tailscale.")
                body.addView(action("Reset client preferences"){
                    protectClientScreen=false;startFullscreen=true;overlayButton=true;showStats=true;statsMode.isChecked=true;stretchMode.isChecked=false
                    decodeSettings=DecodeSettings();autoRecovery=false;audioBuffer=60;volume=100;directTouch=false;mouseSpeed=100;invertScroll=false
                    gamepadEnabled=true;padDeadzone=0;invertLeft=false;invertRight=false;padMap=StreamingGamepad.PAD_FLAGS.copyOf()
                    keyboardEnabled=true;mouseEnabled=true;shortcuts=true;warnings=true
                    intArrayOf(android.view.KeyEvent.KEYCODE_M,android.view.KeyEvent.KEYCODE_D,android.view.KeyEvent.KEYCODE_W,android.view.KeyEvent.KEYCODE_I).copyInto(hotkeys)
                    applyInputPrefs();savePrefs();android.widget.Toast.makeText(this,"Client preferences reset. Saved computers retained.",android.widget.Toast.LENGTH_SHORT).show()
                })
            }
        }
        android.app.AlertDialog.Builder(this).setTitle(keys[index]).setView(scroll).setPositiveButton("Done"){_,_->savePrefs()}.show()
    }
    private fun showMappings(){
        val flags=StreamingGamepad.PAD_FLAGS;val names=StreamingGamepad.PAD_NAMES
        val body=column().apply{setBackgroundColor(UI_BG);setPadding(dp(10),dp(10),dp(10),dp(10))}
        val scroll=android.widget.ScrollView(this).apply{addView(body)}
        val draft=padMap.copyOf()
        val outputs=arrayOf("Unmapped",*names)
        for(i in flags.indices){
            val line=row();line.addView(label(names[i]),LinearLayout.LayoutParams(0,-2,1f))
            val spinner=android.widget.Spinner(this)
            spinner.adapter=android.widget.ArrayAdapter(this,android.R.layout.simple_spinner_dropdown_item,outputs)
            spinner.setSelection(flags.indexOf(draft[i])+1)
            spinner.onItemSelectedListener=object:android.widget.AdapterView.OnItemSelectedListener{
                override fun onNothingSelected(p:android.widget.AdapterView<*>?){}
                override fun onItemSelected(p:android.widget.AdapterView<*>?,v:View?,pos:Int,id:Long){draft[i]=if(pos==0)0 else flags[pos-1]}
            }
            line.addView(spinner,LinearLayout.LayoutParams(0,-2,1f));body.addView(line)
        }
        android.app.AlertDialog.Builder(this).setTitle("Controller mapping").setView(scroll)
            .setPositiveButton("Save"){_,_->padMap=draft;applyInputPrefs();savePrefs()}
            .setNeutralButton("Reset"){_,_->padMap=flags.copyOf();applyInputPrefs();savePrefs()}
            .setNegativeButton("Cancel",null).show()
    }
    private fun showPadTest(){
        if(receiver!=null)return
        testingPad=true;gamepad.refreshDevices()
        val report=label(gamepad.rawReport(),15f,UI_TEXT).apply{setBackgroundColor(UI_BG);setPadding(dp(16),dp(16),dp(16),dp(16));isFocusableInTouchMode=true}
        val dialog=android.app.AlertDialog.Builder(this).setTitle("Controller test").setView(report).setPositiveButton("Done",null).create()
        dialog.setOnKeyListener{_,_,e->gamepad.key(e)}
        report.setOnGenericMotionListener{_,e->gamepad.motion(e)}
        val handler=android.os.Handler(mainLooper)
        val refresh=object:Runnable{override fun run(){if(dialog.isShowing){report.text=gamepad.rawReport();handler.postDelayed(this,100)}}}
        dialog.setOnDismissListener{testingPad=false;gamepad.neutralize();handler.removeCallbacks(refresh)}
        dialog.show();report.requestFocus();handler.post(refresh)
    }

    private fun showPairing(){
        if(receiver!=null||capabilityProbe!=null){status.text="Stop receiving before changing pairing.";return}
        val host=SecurePairing.parseHost(address.text.toString())?:run{status.text="Enter Windows Tailscale IPv4 first.";return}
        try{
            val key=SecurePairing.read(this,host)?:SecurePairing.generate(this,host)
            val code=SecurePairing.code(key)
            val value=label(code,18f,UI_TEXT,true).apply{setTextIsSelectable(true);setPadding(dp(16),dp(12),dp(16),dp(12))}
            val body=column().apply{setPadding(dp(16),dp(8),dp(16),dp(8));addView(label("Paste this private key into the Windows host Session page. Keep it private. Tailscale encrypts the connection.",14f,UI_TEXT));addView(value)}
            val dialog=android.app.AlertDialog.Builder(this).setTitle("Pair with Windows").setView(body)
                .setPositiveButton("Copy key"){_,_->
                    val clip=android.content.ClipData.newPlainText("Velora private pairing key",code)
                    if(Build.VERSION.SDK_INT>=33)clip.description.extras=android.os.PersistableBundle().apply{putBoolean("android.content.extra.IS_SENSITIVE",true)}
                    (getSystemService(Context.CLIPBOARD_SERVICE) as android.content.ClipboardManager).setPrimaryClip(clip)
                }
                .setNeutralButton("Forget key"){_,_->
                    android.app.AlertDialog.Builder(this).setTitle("Forget pairing?").setMessage("The old Windows key will stop working. Pair again to generate a new one.")
                        .setPositiveButton("Forget"){_,_->runCatching{SecurePairing.forget(this,host)}.onSuccess{status.text="Pairing forgotten."}.onFailure{status.text="Could not forget pairing."}}
                        .setNegativeButton("Cancel",null).show()
                }.setNegativeButton("Close",null).create()
            dialog.window?.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
            dialog.show()
            dialog.window?.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        }catch(e:Exception){status.text="Cannot open pairing key. Forget it in Network settings or clear app's pairing data."}
    }

    private fun startReceiver() {
        if (Build.VERSION.SDK_INT >= 37 && applicationInfo.targetSdkVersion >= 37 &&
            checkSelfPermission(LOCAL_PERMISSION) != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(arrayOf(LOCAL_PERMISSION), 17)
            status.text = "Allow local-network access, then tap Start receiving."
            return
        }
        val raw = address.text.toString().trim()
        val octets = raw.split('.').map { it.toIntOrNull() }
        if (octets.size != 4 || octets.any { it == null || it !in 0..255 }) {
            status.text = "Enter the Windows PC IPv4 address."
            return
        }
        if (!preview.holder.surface.isValid) {
            status.text = "Video surface not ready; try again."
            return
        }
        val host = InetAddress.getByAddress(ByteArray(4) { octets[it]!!.toByte() })
        val local:InetAddress
        val key:ByteArray
        try{
            local=SecurePairing.localAddress(this,host)
            val saved=SecurePairing.read(this,host)
            if(saved==null){status.text="Pair with Windows first, then start receiving.";showPairing();return}
            key=saved
        }catch(e:Exception){status.text="Secure connection unavailable: ${e.message}";return}
        savePrefs()
        localInputAllowed=true
        sessionLabel=profileName.text.toString().trim().ifBlank{raw}
        retrying=false
        lastSessionFailure=""
        lastSessionDiagnostic="Waiting for host; port $videoPort; decoder ${decodeSettings.decoder}"
        val probe=CapabilityProbe(host,local,videoPort+2,decodeSettings.decoder,key){message->
            runOnUiThread {
                if(capabilityProbe!=null){
                    stopReceiver()
                    status.text=message
                    lastSessionDiagnostic=message
                    lastSessionFailure=message
                }
            }
        }
        capabilityProbe=probe
        probe.start()
        beginAttempt(host,probe,false)
    }

    private fun beginAttempt(host:InetAddress,probe:CapabilityProbe,retry:Boolean) {
        if(capabilityProbe!==probe || !preview.holder.surface.isValid) return
        lateinit var session: VideoReceiver
        probe.resetAuthorization()
        gamepad.reset()
        gamepad.refreshDevices()
        applyInputPrefs()
        desktopInput.configure(tcpMode.isChecked && desktopMode.isChecked)
        session = VideoReceiver(host, probe.local, preview.holder.surface, true,videoPort,decodeSettings, gamepad, desktopInput,
            { w,h -> runOnUiThread { if(receiver===session)preview.imageSize(w,h) } },
            { msg -> runOnUiThread {
                if (receiver === session) {
                    status.text = msg
                    lastSessionDiagnostic=msg
                    if(warnings && msg.contains("error",true))statsOverlay.setTextColor(UI_WARN) else statsOverlay.setTextColor(UI_TEXT)
                    updateOverlay()
                    statsOverlay.text = msg.lineSequence().take(if (msg.contains("UDP+FEC")) 4 else 2).joinToString("\n")
                }
            } },
            probe,retry,
            { error -> runOnUiThread {
                if (receiver === session && capabilityProbe===probe) {
                    receiver = null
                    desktopInput.configure(false)
                    stopAudio()
                    if(error!=null)lastSessionFailure=error
                    if(error!=null && autoRecovery && !retrying && preview.holder.surface.isValid) {
                        retrying=true
                        probe.phase="STARTING"
                        lastSessionDiagnostic=error
                        statsOverlay.text="Recovering over TCP at negotiated quality…"
                        statsOverlay.visibility=View.VISIBLE
                        android.os.Handler(mainLooper).postDelayed({beginAttempt(host,probe,true)},350)
                    } else {
                        val message=error ?: "Stream ended. $lastSessionDiagnostic"
                        stopReceiver()
                        lastSessionDiagnostic=message
                        status.text=message
                    }
                }
            } }
        )
        receiver = session
        button.text = "Stop"
        updateConnectionOptions()
        statsOverlay.text = if(retry) "Waiting for safe TCP recovery…" else "Waiting for host..."
        setFullscreen(startFullscreen)
        if (tcpMode.isChecked && audioMode.isChecked) {
            lateinit var audioSession: StreamAudioReceiver
            audioSession = StreamAudioReceiver(host,probe.local,videoPort+1,audioBuffer,volume,{probe.authorized}) { msg ->
                runOnUiThread {
                    if (audioReceiver === audioSession) { audioStatus.text = msg;lastAudioLabel=msg }
                }
            }
            audioReceiver = audioSession
            audioStatus.text = "Audio: starting"
            lastAudioLabel="Audio: starting"
            audioSession.start()
        } else {
            audioStatus.text = "Audio: disabled"
            lastAudioLabel="Audio: disabled"
        }
        session.start()
    }

    private fun immersive(value: Boolean) {
        if (Build.VERSION.SDK_INT >= 30) {
            window.insetsController?.let { controller ->
                if (value) {
                    controller.systemBarsBehavior = android.view.WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
                    controller.hide(android.view.WindowInsets.Type.systemBars())
                } else controller.show(android.view.WindowInsets.Type.systemBars())
            }
        } else {
            @Suppress("DEPRECATION")
            window.decorView.systemUiVisibility = if (value)
                View.SYSTEM_UI_FLAG_FULLSCREEN or View.SYSTEM_UI_FLAG_HIDE_NAVIGATION or View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                else 0
        }
    }

    private fun updateOverlay() {
        if(!::toolbar.isInitialized)return
        statsOverlay.visibility=if(receiver!=null&&(showStats||capabilityProbe?.phase!="PLAYING"))View.VISIBLE else View.GONE
        toolbar.visibility=if(receiver!=null&&overlayButton)View.VISIBLE else View.GONE
    }
    private fun setFullscreen(value:Boolean) {
        if(!::rootPanel.isInitialized||!::homePanel.isInitialized)return
        fullscreen=value&&receiver!=null
        if(!fullscreen)desktopInput.releaseAll()
        homePanel.visibility=if(receiver==null)View.VISIBLE else View.GONE
        if(protectClientScreen&&receiver!=null)window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        else window.clearFlags(WindowManager.LayoutParams.FLAG_SECURE)
        immersive(fullscreen)
        rootPanel.requestApplyInsets()
        updateOverlay()
    }
    private fun openSessionMenu(){
        if(receiver==null)return
        if(toolbar.visibility!=View.VISIBLE){toolbar.visibility=View.VISIBLE;toolbar.post{showSessionMenu()}}
        else showSessionMenu()
    }
    private fun showSessionMenu() {
        if(receiver==null)return
        val menu=android.widget.PopupMenu(this,menuButton)
        menu.menu.add(0,1,0,if(fullscreen)"Windowed view" else "Full screen")
        menu.menu.add(0,2,1,if(showStats)"Hide statistics" else "Show statistics")
        menu.menu.add(0,3,2,if(preview.stretch)"Fit video" else "Stretch video")
        if(desktopInput.enabled){
            menu.menu.add(0,4,3,if(localInputAllowed)"Pause desktop input" else "Resume desktop input")
            if(localInputAllowed){
                menu.menu.add(0,5,4,if(desktopInput.directTouch)"Use trackpad" else "Use direct touch")
                menu.menu.add(0,6,5,"Type on Windows")
                menu.menu.add(0,7,6,"Paste phone text…")
                menu.menu.add(0,8,7,"Special keys…")
            }
        }
        menu.menu.add(0,9,8,"Connection details")
        menu.menu.add(0,10,10,"Disconnect")
        menu.menu.add(0,11,9,"Hide menu button (Back to reopen)")
        menu.setOnMenuItemClickListener{item->
            when(item.itemId){
                1->setFullscreen(!fullscreen)
                2->{showStats=!showStats;statsMode.isChecked=showStats;updateOverlay();savePrefs()}
                3->{stretchMode.isChecked=!preview.stretch}
                4->{desktopInput.releaseAll();localInputAllowed=!localInputAllowed}
                5->{desktopInput.toggleTouch();directTouch=desktopInput.directTouch;savePrefs()}
                6->typeText()
                7->typeText(true)
                8->specialKeys()
                9->android.app.AlertDialog.Builder(this).setTitle(sessionLabel)
                    .setMessage(address.text.toString()+"\n"+lastAudioLabel+"\n\n"+statsOverlay.text)
                    .setPositiveButton("Close",null).show()
                10->stopReceiver()
                11->{overlayButton=false;updateOverlay();savePrefs()}
            }
            true
        }
        menu.show()
    }

    private fun specialKeys() {
        if(receiver==null||!desktopInput.enabled||!localInputAllowed)return
        val names=arrayOf("Escape","Enter","Tab","Windows / Start","Backspace")
        val keys=intArrayOf(0x1b,0x0d,0x09,0x5b,0x08)
        android.app.AlertDialog.Builder(this).setTitle("Send a key to Windows")
            .setItems(names){_,index->if(receiver!=null&&localInputAllowed)desktopInput.tapKey(keys[index])}
            .setNegativeButton("Cancel",null).show()
    }
    private fun typeText(paste:Boolean=false) {
        if(!desktopInput.enabled||!localInputAllowed||receiver==null)return
        desktopInput.releaseAll()
        val field=EditText(this).apply {
            hint="Text to type on Windows";setSingleLine(true)
            filters=arrayOf(android.text.InputFilter.LengthFilter(64))
        }
        if(paste){
            val clipboard=getSystemService(CLIPBOARD_SERVICE) as android.content.ClipboardManager
            val clip=runCatching{clipboard.primaryClip}.getOrNull()
            if(clip!=null&&clip.itemCount>0)field.setText((clip.getItemAt(0).text?.toString() ?: "").take(64))
        }
        val dialog=android.app.AlertDialog.Builder(this)
            .setTitle(if(paste)"Paste text to Windows (up to 64 characters)" else "Type on Windows")
            .setView(field)
            .setPositiveButton("Send"){_,_->if(receiver!=null&&localInputAllowed)desktopInput.text(field.text.toString())}
            .setNeutralButton("Enter"){_,_->if(receiver!=null&&localInputAllowed)desktopInput.tapKey(0x0d)}
            .setNegativeButton("Cancel",null).create()
        field.requestFocus();dialog.show()
        dialog.window?.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_STATE_ALWAYS_VISIBLE)
    }
    // API 24–32 use Activity's legacy callback. API 33+ registers above.
    @android.annotation.SuppressLint("GestureBackNavigation")
    @Deprecated("Legacy Android Back callback")
    override fun onBackPressed() = handleSessionBack()

    private fun handleSessionBack() {
        if(receiver==null && capabilityProbe!=null){stopReceiver();return}
        if(receiver!=null) {
            if(!overlayButton)openSessionMenu()
            else if(fullscreen)setFullscreen(false)
            else android.app.AlertDialog.Builder(this).setTitle("Disconnect from ${sessionLabel}?")
                .setNegativeButton("Cancel",null).setPositiveButton("Disconnect"){_,_->stopReceiver()}.show()
        } else if (android.os.Build.VERSION.SDK_INT >= 33) finish() else super.onBackPressed()
    }

    private fun stopAudio() {
        val old = audioReceiver
        audioReceiver = null
        old?.stop()
        if (::audioStatus.isInitialized) audioStatus.text = "Audio: stopped"
    }

    private fun stopReceiver() {
        capabilityProbe?.close();capabilityProbe=null;retrying=false
        stopAudio()
        localInputAllowed=true
        desktopInput.configure(false)
        gamepad.reset()
        val old = receiver
        receiver = null
        old?.stop()
        setFullscreen(false)
        if (::button.isInitialized) {
            button.text = "Start receiving"
            status.text = "Stopped."
            updateConnectionOptions()
        }
    }

    override fun surfaceCreated(holder: SurfaceHolder) {}
    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {}
    override fun surfaceDestroyed(holder: SurfaceHolder) = stopReceiver()
    override fun onPause() {
        // Focus loss is not a request to disconnect. Release held inputs only.
        gamepad.neutralize()
        desktopInput.releaseAll()
        super.onPause()
    }

    override fun onStop() {
        inputManager?.unregisterInputDeviceListener(deviceListener)
        inputManager = null
        // Stop when the activity is no longer visible. surfaceDestroyed also
        // stops the stream if the video surface ceases to exist.
        stopReceiver()
        super.onStop()
    }
    private fun dp(value: Int) = (value * resources.displayMetrics.density + 0.5f).toInt()
}


// RSP_STABILITY_V3. Read-only capability listener; video/control protocol unchanged.
internal class CapabilityProbe(private val host:InetAddress,val local:InetAddress,private val port:Int,
    private val decoder:String,private val key:ByteArray,private val failed:(String)->Unit) {
    @Volatile var authorized=false
        private set
    fun resetAuthorization(){authorized=false;accepted=null}
    @Volatile var phase="STARTING"
    @Volatile var accepted:NegotiatedDecoder?=null
        private set
    private val active=AtomicBoolean(true)
    @Volatile private var server:ServerSocket?=null
    fun start(){
        Thread({
            try {
                ServerSocket().use { listener ->
                    server=listener
                    listener.reuseAddress=true
                    listener.bind(InetSocketAddress(local,port))
                    listener.soTimeout=400
                    while(active.get()){
                        try {
                            listener.accept().use { sock ->
                                if(sock.inetAddress!=host)return@use
                                sock.soTimeout=1000
                                SecurePairing.authenticateHost(sock,key)
                                val input=sock.getInputStream()
                                val line=StringBuilder()
                                val deadline=System.nanoTime()+900_000_000L
                                while(line.length<160&&System.nanoTime()<deadline){
                                    val c=input.read()
                                    if(c<0||c==10)break
                                    if(c!=13)line.append(c.toChar())
                                }
                                val request=line.toString()
                                val answer=if(request=="RSP3 STATUS")phase else {
                                    val parts=request.split(' ')
                                    val values=parts.drop(2).map{it.toIntOrNull()}
                                    if(phase !in listOf("READY","RETRY_READY")||parts.size!=6||parts[0]!="RSP3"||parts[1]!="CHECK"||values.any{it==null})"NO"
                                    else {
                                        val (w,h,fps,mbps)=values.map{it!!}
                                        if(w !in 2..4096||h !in 2..2160||fps !in 24..120||mbps !in 1..50)"NO"
                                        else {
                                            val found=runCatching{avcCandidates(decoder,w,h,fps,mbps).firstOrNull()}.getOrNull()
                                            if(found==null)"NO" else {
                                                accepted=NegotiatedDecoder(found.name,w,h,fps,mbps)
                                                authorized=true
                                                "YES "+found.name.replace(Regex("[\\r\\n]")," ").take(90)
                                            }
                                        }
                                    }
                                }
                                sock.getOutputStream().write(("RSP3 "+answer+"\n").toByteArray(Charsets.UTF_8))
                            }
                        } catch(_:java.io.IOException){}
                    }
                }
            }catch(e:Exception){if(active.get())failed("Capability listener port $port failed: ${e.message}")}
        },"Velora-capabilities").apply{isDaemon=true;start()}
    }
    fun close(){authorized=false;active.set(false);phase="STOPPED";try{server?.close()}catch(_:Exception){}}
}
