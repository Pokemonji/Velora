package com.example.velora

import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.net.SocketTimeoutException
import java.util.ArrayDeque
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

// RSP_SPLIT_RX_V1: the UDP receiver exclusively owns the assembler and this
// bounded handoff; the existing video/capture thread exclusively owns MediaCodec.
internal data class QueuedHybridPicture(
    val picture: HybridPicture,
    val arrivalNanos: Long,
    val generation: Long
)
internal data class HybridQueueStats(
    val depth: Int,
    val waitingForKey: Boolean,
    val discarded: Long,
    val overruns: Long,
    val decoderFailures: Long,
    val maxWaitMs: Long,
    val highWater: Int
)

internal class HybridDecodeQueue(
    // RSP_SMOOTH_RX_V1: hold short repair bursts without losing reference chains.
    private val capacity: Int = 8,
    private val maxAgeNs: Long = 135_000_000L,
    private val startupGrace: Boolean = false
) {
    init { require(capacity > 0 && maxAgeNs > 0) }
    private val lock = ReentrantLock()
    private val ready = lock.newCondition()
    private val frames = ArrayDeque<QueuedHybridPicture>()
    private var generation = 0L
    private var waitingForKey = true
    private var closed = false
    private var discarded = 0L
    private var overruns = 0L
    private var decoderFailures = 0L
    private var maxWaitNs = 0L
    private var highWater = 0
    private var graceUntil = 0L
    // Callback only posts work to the codec handler; no codec operations under this lock.
    private var wake: (() -> Unit)? = null
    fun setWakeListener(listener: (() -> Unit)?) = lock.withLock { wake = listener }
    private fun inGrace(now: Long) = startupGrace && now < graceUntil
    private fun cap(now: Long) = if (inGrace(now)) maxOf(capacity, 8) else capacity
    private fun ageLimit(now: Long) = if (inGrace(now)) maxOf(maxAgeNs, 125_000_000L) else maxAgeNs
    fun capacityNow(): Int = lock.withLock { cap(System.nanoTime()) }

    fun isGenerationCurrent(value: Long): Boolean = lock.withLock {
        !closed && !waitingForKey && value == generation
    }
    fun codecFailed(value: Long) = lock.withLock {
        decoderFailures++
        if (!closed && value == generation) invalidateLocked()
        Unit
    }

    // Never drop an arbitrary P picture and continue feeding dependent P pictures.
    // Invalidate the pending reference chain and wait for a complete IDR instead.
    private fun invalidateLocked() {
        discarded += frames.size.toLong()
        frames.clear()
        if (!waitingForKey) generation++
        waitingForKey = true
        graceUntil = 0L
        ready.signalAll()
        wake?.invoke()
    }

    // If a fresh independently decodable keyframe is already queued, restart
    // there rather than discarding it and waiting for another round trip.
    // Only the suffix after the newest IDR can be carried to a new generation.
    private fun recoverQueuedKeyLocked(now: Long, slotsNeeded: Int): Boolean {
        val queued = frames.toList()
        val keyIndex = queued.indexOfLast { it.picture.key }
        if (keyIndex < 0 || now-queued[keyIndex].arrivalNanos > ageLimit(now) ||
            queued.size-keyIndex+slotsNeeded > cap(now)) return false
        discarded += keyIndex.toLong()
        frames.clear()
        generation++
        waitingForKey = false
        graceUntil = if (startupGrace) now+180_000_000L else 0L
        for (item in queued.drop(keyIndex)) frames.addLast(item.copy(generation = generation))
        ready.signalAll()
        wake?.invoke()
        return true
    }

    fun loss() = lock.withLock {
        if (!closed) invalidateLocked()
        Unit
    }

    fun offer(picture: HybridPicture, now: Long = System.nanoTime()) = lock.withLock {
        if (closed) return@withLock
        val oldest = frames.peekFirst()
        if (frames.size >= cap(now) || (oldest != null && now-oldest.arrivalNanos > ageLimit(now))) {
            overruns++
            if (picture.key || !recoverQueuedKeyLocked(now, 1)) invalidateLocked()
        }
        if (waitingForKey && !picture.key) {
            discarded++
            return@withLock
        }
        if (waitingForKey) {
            waitingForKey = false
            // Brief allowance for actual codec reconfiguration only, not sustained latency.
            if (startupGrace) graceUntil = now + 180_000_000L
        }
        frames.addLast(QueuedHybridPicture(picture, now, generation))
        highWater = maxOf(highWater, frames.size)
        ready.signal()
        wake?.invoke()
    }

    // Deterministic, non-blocking primitive used by the tests.
    fun pollAt(now: Long): QueuedHybridPicture? = lock.withLock { pollLocked(now) }

    private fun pollLocked(now: Long): QueuedHybridPicture? {
        var first = frames.peekFirst() ?: return null
        var age = (now-first.arrivalNanos).coerceAtLeast(0L)
        if (age > ageLimit(now)) {
            overruns++
            if (!recoverQueuedKeyLocked(now, 0)) {
                invalidateLocked()
                return null
            }
            first = frames.peekFirst() ?: return null
            age = (now-first.arrivalNanos).coerceAtLeast(0L)
        }
        maxWaitNs = maxOf(maxWaitNs, age)
        val result = frames.removeFirst()
        // Once startup has caught up, return to the strict live queue.
        if (!result.picture.key && frames.size <= 1) graceUntil = 0L
        return result
    }

    // A tiny interruptible wait lets MediaCodec output drain even on an idle desktop.
    fun take(waitNs: Long): QueuedHybridPicture? = lock.withLock {
        var remaining = waitNs
        while (!closed && frames.isEmpty() && remaining > 0L) {
            remaining = ready.awaitNanos(remaining)
        }
        if (closed) null else pollLocked(System.nanoTime())
    }

    fun isCurrent(item: QueuedHybridPicture): Boolean = lock.withLock {
        !closed && item.generation == generation
    }

    fun decoderFailed(item: QueuedHybridPicture) = lock.withLock {
        decoderFailures++
        // A network loss may already have invalidated this frame and queued
        // a newer IDR; in that case do not discard the newer generation.
        if (!closed && item.generation == generation) invalidateLocked()
        Unit
    }

    fun snapshot(): HybridQueueStats = lock.withLock {
        HybridQueueStats(frames.size, waitingForKey, discarded, overruns,
            decoderFailures, maxWaitNs / 1_000_000L, highWater)
    }

    fun close() = lock.withLock {
        closed = true
        frames.clear()
        ready.signalAll()
        wake?.invoke()
    }
}

internal data class HybridRxSnapshot(
    val packets: Long = 0,
    val complete: Long = 0,
    val keyframes: Long = 0,
    val repaired: Long = 0,
    val expired: Long = 0,
    val firstPacketMs: Long = -1,
    val firstPictureMs: Long = -1,
    val firstKeyMs: Long = -1,
    val error: String? = null,
    val rttMs: Long = 0,
    val nackRequests: Long = 0,
    val repairDeadlineMs: Long = 30
)

internal class HybridUdpReception(
    private val udp: DatagramSocket,
    private val host: InetAddress,
    private val sourcePort: Int,
    private val sessionActive: AtomicBoolean,
    private val peerClosed: AtomicBoolean,
    private val connectedAt: Long,
    private val queue: HybridDecodeQueue
) {
    private val stopped = AtomicBoolean(false)
    private val state = AtomicReference(HybridRxSnapshot())
    private val worker = Thread({ run() }, "Velora-udp-reception").apply { isDaemon = true }
    fun start() = worker.start()
    fun isRunning(): Boolean = worker.isAlive
    fun snapshot(): HybridRxSnapshot = state.get()

    private fun run() {
        var packets = 0L
        var complete = 0L
        var keyframes = 0L
        var firstPacketMs = -1L
        var firstPictureMs = -1L
        var firstKeyMs = -1L
        var observedLoss = 0L
        var failure: String? = null
        val assembler = HybridVideoAssembler() // only this thread touches it
        val feedback = AdaptiveFeedback(udp, host, sourcePort)
        val bytes = ByteArray(HybridVideoAssembler.HEADER + HybridVideoAssembler.PAYLOAD)
        val datagram = DatagramPacket(bytes, bytes.size)
        var lastPublish = System.nanoTime()

        fun elapsedMs(now: Long) = ((now-connectedAt).coerceAtLeast(0L))/1_000_000L
        fun publish(now: Long, force: Boolean = false) {
            if (!force && now-lastPublish < 50_000_000L) return
            state.set(HybridRxSnapshot(packets, complete, keyframes,
                assembler.recovered, assembler.expired, firstPacketMs, firstPictureMs,
                firstKeyMs, failure, if (feedback.isActive(now)) feedback.rttMs() else 0L, feedback.requests,
                assembler.deadlineNs()/1_000_000L))
            lastPublish = now
        }

        try {
            while (!stopped.get() && sessionActive.get() && !peerClosed.get()) {
                try {
                    datagram.length = bytes.size
                    udp.receive(datagram)
                    if (datagram.address == host && datagram.port == sourcePort) {
                        val now = System.nanoTime()
                        if (!feedback.receive(datagram, now, assembler)) {
                            packets++
                            if (firstPacketMs < 0) firstPacketMs = elapsedMs(now)
                            assembler.accept(datagram, now)
                        }
                    }
                } catch (_: SocketTimeoutException) {
                    // Also poll expired partial frames on a quiet connection.
                }
                while (!stopped.get() && sessionActive.get() && !peerClosed.get()) {
                    val now = System.nanoTime()
                    val picture = assembler.poll(now)
                    if (assembler.expired != observedLoss) {
                        observedLoss = assembler.expired
                        queue.loss()
                    }
                    if (picture == null) break
                    complete++
                    if (firstPictureMs < 0) firstPictureMs = elapsedMs(now)
                    if (picture.key) {
                        keyframes++
                        if (firstKeyMs < 0) firstKeyMs = elapsedMs(now)
                    }
                    queue.offer(picture, now)
                }
                val tickNow = System.nanoTime()
                feedback.tick(tickNow, assembler, complete, assembler.expired, queue.snapshot().depth)
                publish(tickNow)
            }
        } catch (e: Exception) {
            if (!stopped.get() && sessionActive.get() && !peerClosed.get()) {
                failure = e.message ?: e.javaClass.simpleName
            }
        } finally {
            publish(System.nanoTime(), true)
            queue.close()
        }
    }

    fun close() {
        stopped.set(true)
        udp.close() // wakes blocking receive immediately
        queue.close() // wakes decoding thread
        try { worker.join(1000) } catch (_: InterruptedException) { Thread.currentThread().interrupt() }
    }
}

// No Android/codec dependencies: the check runs once before starting hybrid video.
internal fun hybridDecodeQueueSelfTest() {
    fun p(id: Long, key: Boolean = false) =
        HybridPicture(id, id, 1280, 720, key, byteArrayOf(1))
    val q = HybridDecodeQueue(capacity = 2, maxAgeNs = 100)
    q.offer(p(0), 0)
    check(q.pollAt(0) == null && q.snapshot().discarded == 1L)
    q.offer(p(1, true), 1)
    val old = checkNotNull(q.pollAt(2))
    q.offer(p(2), 3)
    q.offer(p(3), 4)
    q.offer(p(4), 5) // overrun: discard dependency chain, do not accept P picture
    check(q.snapshot().overruns == 1L && q.snapshot().waitingForKey)
    check(!q.isCurrent(old) && q.pollAt(6) == null)
    q.offer(p(5, true), 7)
    q.decoderFailed(old) // a stale failed decode must not clear the newer keyframe
    check(q.pollAt(8)?.picture?.id == 5L)
    q.offer(p(6), 9)
    check(q.pollAt(111) == null && q.snapshot().waitingForKey)
    q.offer(p(7, true), 112)
    val fresh = checkNotNull(q.pollAt(113))
    q.decoderFailed(fresh)
    check(q.snapshot().waitingForKey && q.snapshot().decoderFailures == 2L)
    q.offer(p(8, true), 114)
    q.loss()
    check(q.pollAt(115) == null && q.snapshot().waitingForKey)
    q.close()
    q.offer(p(9, true), 116)
    check(q.pollAt(116) == null)

    val grace = HybridDecodeQueue(startupGrace = true)
    grace.offer(p(1, true), 1_000_000L)
    check(grace.pollAt(2_000_000L)?.picture?.id == 1L)
    for (id in 2L..7L) grace.offer(p(id), id * 10_000_000L)
    check(grace.snapshot().depth == 6 && grace.snapshot().overruns == 0L)
    for (id in 2L..7L) check(grace.pollAt(75_000_000L)?.picture?.id == id)
    for (id in 8L..13L) grace.offer(p(id), 80_000_000L)
    check(grace.snapshot().depth == 6 && grace.snapshot().overruns == 0L)
    for (id in 8L..13L) check(grace.pollAt(90_000_000L)?.picture?.id == id)
    for (id in 14L..22L) grace.offer(p(id), 100_000_000L)
    check(grace.snapshot().waitingForKey && grace.snapshot().overruns == 1L)
    grace.close()

    val salvage = HybridDecodeQueue(capacity = 4, maxAgeNs = 100)
    salvage.offer(p(0,true),0)
    val original = checkNotNull(salvage.pollAt(1))
    salvage.offer(p(1),2)
    salvage.offer(p(2),3)
    salvage.offer(p(3,true),4)
    salvage.offer(p(4),5)
    salvage.offer(p(5),6)
    check(!salvage.isCurrent(original) && !salvage.snapshot().waitingForKey)
    for (id in 3L..5L) check(salvage.pollAt(7)?.picture?.id == id)
    salvage.offer(p(6),10)
    salvage.offer(p(7,true),90)
    salvage.offer(p(8),95)
    check(salvage.pollAt(115)?.picture?.id == 7L)
    check(salvage.pollAt(115)?.picture?.id == 8L)
    check(salvage.snapshot().overruns == 2L)
    salvage.close()
}

// RSP_ADAPTIVE_V1: independent feedback packets on the existing bound
// UDP socket. Every response must come from the negotiated TCP peer/port.
private class AdaptiveFeedback(
    private val udp: DatagramSocket,
    private val host: InetAddress,
    private val port: Int
) {
    private var pending = 0L
    private var lastProbe = 0L
    private var lastReport = 0L
    private var previousComplete = 0L
    private var previousExpired = 0L
    private var depthSum = 0L
    private var depthSamples = 0L
    private var lastDepthSample=0L
    private var reportSeq = 0
    private var rtt = 0L
    private var jitter = 0L
    private var lastEcho = 0L
    var requests = 0L
        private set
    fun rttMs(): Long = rtt
    fun isActive(now: Long): Boolean = lastEcho != 0L && now-lastEcho <= 2_000_000_000L
    private fun send(data: ByteArray) {
        try { udp.send(DatagramPacket(data, data.size, host, port)) }
        catch (e: java.io.IOException) { if (!udp.isClosed) System.err.println("VeloraUDP feedback send failed: ${e.message}") }
    }
    fun receive(packet: DatagramPacket, now: Long, assembler: HybridVideoAssembler): Boolean {
        if (packet.length != 12) return false
        val b = java.nio.ByteBuffer.wrap(packet.data, packet.offset, packet.length).slice()
        if (b.int != 0x52535054) return false // RSPT
        val stamp = b.long
        if (pending != 0L && pending == stamp && now >= stamp) {
            val sample = ((now-stamp)/1_000_000L).coerceIn(1L, 1000L)
            if (rtt == 0L) { rtt = sample; jitter = 0L }
            else {
                jitter = (jitter*3L + kotlin.math.abs(sample-rtt))/4L
                rtt = (rtt*3L + sample)/4L
            }
            lastEcho = now
            pending = 0L
            assembler.updateRtt(rtt,jitter)
        }
        return true
    }
    fun tick(now: Long, assembler: HybridVideoAssembler, complete: Long, expired: Long, queueDepth: Int) {
        if (lastProbe == 0L || now-lastProbe >= 200_000_000L) {
            pending = now
            lastProbe = now
            send(java.nio.ByteBuffer.allocate(12).putInt(0x52535050).putLong(now).array())
        }
        if (!isActive(now)) { assembler.resetRtt(); return }
        val nack = assembler.repairRequest(now)
        if (nack != null) {
            val b = java.nio.ByteBuffer.allocate(8+nack.second.size*2)
                .putInt(0x5253504E).putInt(nack.first.toInt())
            for (i in nack.second) b.putShort(i.toShort())
            send(b.array())
            requests++
        }
        if(lastDepthSample==0L||now-lastDepthSample>=20_000_000L){
            depthSum+=queueDepth;depthSamples++;lastDepthSample=now
        }
        if (lastReport == 0L || now-lastReport >= 500_000_000L) {
            val c = (complete-previousComplete).coerceIn(0L, 1000L)
            val e = (expired-previousExpired).coerceIn(0L, 1000L)
            send(java.nio.ByteBuffer.allocate(24).putInt(0x52535052).putInt(reportSeq++)
                .putInt(c.toInt()).putInt(e.toInt()).putInt(rtt.toInt())
                .putInt((depthSum/depthSamples.coerceAtLeast(1L)).toInt().coerceIn(0,64)).array())
            depthSum=0;depthSamples=0
            previousComplete = complete
            previousExpired = expired
            lastReport = now
        }
    }
}

// Called only by the session monitor, using the same monotonic clock as reception.
internal class KeyframeRequestGate {
    private var waitingSince: Long? = null
    private var lastRequest: Long? = null

    fun due(now: Long, waiting: Boolean): Boolean {
        if (!waiting) {
            waitingSince = null
            return false
        }
        val start = waitingSince ?: now.also { waitingSince = it }
        if (now - start < 10_000_000L) return false
        val last = lastRequest
        // The host may hold a request until 350 ms after its last refresh.
        // Give that refresh delivery time before retrying the same wait.
        // A separate loss keeps the control channel's original 250 ms limit.
        if (last != null) {
            val retryNs = if (last >= start) 500_000_000L else 250_000_000L
            if (now - last < retryNs) return false
        }
        lastRequest = now
        return true
    }
}
