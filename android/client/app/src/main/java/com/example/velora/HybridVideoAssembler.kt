package com.example.velora

import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.net.DatagramPacket
import java.util.TreeMap

// RSP_HYBRID_V1: 1200-byte datagrams, 8 data fragments per XOR parity group.
// Ordered delivery with a short deadline; a missing access unit is never fed
// to MediaCodec partially. All fields and allocation sizes are validated.
internal data class HybridPicture(val id: Long, val pts: Long, val width: Int,
    val height: Int, val key: Boolean, val bytes: ByteArray)

// RSP_RS2_V1: GF(256), reduction polynomial 0x11d. The sender uses
// coefficient 1..8 within each group. Tables are built once and used
// only in the repair path, never for ordinary complete data frames.
private object Rs2Field {
    private val products = ByteArray(256 * 256) { index ->
        var a = index ushr 8
        var b = index and 255
        var result = 0
        while (b != 0) {
            if (b and 1 != 0) result = result xor a
            a = a shl 1
            if (a and 256 != 0) a = a xor 0x11d
            b = b ushr 1
        }
        result.toByte()
    }
    fun mul(a: Int, b: Int): Int = products[(a shl 8) or b].toInt() and 255
    private val inverses = IntArray(256) { a ->
        if (a == 0) 0 else (1..255).first { b -> mul(a,b) == 1 }
    }
    fun inverse(a: Int): Int {
        require(a != 0)
        return inverses[a]
    }
}

internal class HybridVideoAssembler {
    companion object {
        const val HEADER = 32
        const val PAYLOAD = 1168
        const val GROUP = 8
        const val MAX_FRAME = 4 * 1024 * 1024
        const val WINDOW = 16L // covers 120 ms at 120 FPS without premature eviction
        const val DEADLINE_NS = 30_000_000L
        const val DATA = 0x52535031 // RSP1
        const val PARITY = 0x52535046 // RSPF
        const val PARITY_Q = 0x52535051 // RSPQ
    }
    private class Assembly(val id: Long, val pts: Long, val width: Int,
        val height: Int, val key: Boolean, val size: Int, val count: Int, val first: Long) {
        val bytes = ByteArray(size)
        val seen = BooleanArray(count)
        val fec = arrayOfNulls<ByteArray>((count + GROUP - 1) / GROUP)
        val fecQ = arrayOfNulls<ByteArray>((count + GROUP - 1) / GROUP)
        var received = 0
        var lastProgress = first
        fun length(index: Int) = minOf(PAYLOAD, size - index * PAYLOAD)
    }

    private val partial = TreeMap<Long, Assembly>()
    private var next = 0L
    var recovered = 0L
        private set
    var expired = 0L
        private set
    var packets = 0L
        private set

    fun accept(packet: DatagramPacket, now: Long) {
        if (packet.length !in HEADER + 1..HEADER + PAYLOAD) return
        val b = ByteBuffer.wrap(packet.data, packet.offset, packet.length).slice().order(ByteOrder.BIG_ENDIAN)
        val magic = b.int
        if (magic != DATA && magic != PARITY && magic != PARITY_Q) return
        val id = b.int.toLong() and 0xffffffffL
        val pts = b.long
        val index = b.short.toInt() and 65535
        val count = b.short.toInt() and 65535
        val size = b.int
        val w = b.short.toInt() and 65535
        val h = b.short.toInt() and 65535
        val key = (b.get().toInt() and 1) != 0
        if (id < next || pts < 0 || size !in 1..MAX_FRAME || w !in 1..4096 || h !in 1..2160 ||
            count != (size + PAYLOAD - 1) / PAYLOAD || index >= count) return
        val expected = minOf(PAYLOAD, size - index * PAYLOAD)
        if (magic != DATA && index % GROUP != 0) return
        if (magic == PARITY_Q && count - index < 2) return
        if (packet.length != HEADER + expected) return

        if (id >= next + WINDOW) {
            val newer = id - WINDOW + 1
            expired += newer - next
            next = newer
            partial.headMap(next).clear()
        }
        val a = partial.getOrPut(id) { Assembly(id, pts, w, h, key, size, count, now) }
        if (a.pts != pts || a.width != w || a.height != h || a.key != key ||
            a.size != size || a.count != count) return
        packets++
        val group = index / GROUP
        val before = a.received
        var novelParity = false
        if (magic == DATA) {
            if (!a.seen[index]) {
                System.arraycopy(packet.data, packet.offset + HEADER, a.bytes, index * PAYLOAD, expected)
                a.seen[index] = true
                a.received++
            }
        } else if (magic == PARITY && a.fec[group] == null) {
            a.fec[group] = packet.data.copyOfRange(packet.offset + HEADER, packet.offset + packet.length)
            novelParity = true
        } else if (magic == PARITY_Q && a.fecQ[group] == null) {
            a.fecQ[group] = packet.data.copyOfRange(packet.offset + HEADER, packet.offset + packet.length)
            novelParity = true
        }
        recover(a, group)
        if (a.received > before || novelParity) a.lastProgress = now
    }

    private fun recover(a: Assembly, group: Int) {
        val p = a.fec[group]
        val q = a.fecQ[group]
        if (p == null && q == null) return
        val start = group * GROUP
        val end = minOf(start + GROUP, a.count)
        var missingA = -1
        var missingB = -1
        for (i in start until end) {
            if (!a.seen[i]) {
                if (missingA < 0) missingA = i
                else if (missingB < 0) missingB = i
                else return
            }
        }
        if (missingA < 0 || (missingB >= 0 && (p == null || q == null))) return

        // Decode residual equations only when there really is an erasure.
        // Use unsigned octets; missing short-tail bytes are implicitly zero.
        val useP = p != null
        val useQ = q != null && (!useP || missingB >= 0)
        val px = if (useP) p!!.copyOf() else null
        val qx = if (useQ) q!!.copyOf() else null
        for (i in start until end) {
            if (!a.seen[i]) continue
            val offset = i * PAYLOAD
            val coefficient = i - start + 1
            for (j in 0 until a.length(i)) {
                val value = a.bytes[offset+j].toInt() and 255
                if (px != null) px[j] = (px[j].toInt() xor value).toByte()
                if (qx != null) qx[j] = (qx[j].toInt() xor Rs2Field.mul(coefficient,value)).toByte()
            }
        }

        val ca = missingA - start + 1
        if (missingB < 0) {
            if (px != null) {
                System.arraycopy(px, 0, a.bytes, missingA * PAYLOAD, a.length(missingA))
            } else {
                val residual = qx ?: return
                val inverse = Rs2Field.inverse(ca)
                for (j in 0 until a.length(missingA)) {
                    a.bytes[missingA * PAYLOAD+j] =
                        Rs2Field.mul(inverse, residual[j].toInt() and 255).toByte()
                }
            }
            a.seen[missingA] = true
            a.received++
            recovered++
            return
        }

        // P'=x+y, Q'=ca*x+cb*y in GF(256).
        // x=(Q'+cb*P')/(ca+cb), y=P'+x. Distinct coefficients
        // guarantee a nonzero determinant for any two missing fragments.
        val pResidual = px ?: return
        val qResidual = qx ?: return
        val cb = missingB - start + 1
        val inverse = Rs2Field.inverse(ca xor cb)
        val lenA = a.length(missingA)
        val lenB = a.length(missingB)
        for (j in pResidual.indices) {
            val pv = pResidual[j].toInt() and 255
            val qv = qResidual[j].toInt() and 255
            val x = Rs2Field.mul(inverse, qv xor Rs2Field.mul(cb,pv))
            val y = pv xor x
            if (j < lenA) a.bytes[missingA * PAYLOAD+j] = x.toByte()
            if (j < lenB) a.bytes[missingB * PAYLOAD+j] = y.toByte()
        }
        a.seen[missingA] = true
        a.seen[missingB] = true
        a.received += 2
        recovered += 2
    }

    // RSP_ADAPTIVE_V1: immediate delivery of complete pictures, with bounded
    // RTT-aware repair only when the next picture is actually incomplete.
    private var repairRttMs = 0L
    private var repairJitterMs = 0L
    private var lastNackId = -1L
    private var nackAttempts = 0
    private var lastNackAt = 0L

    fun updateRtt(rttMs: Long, jitterMs: Long) {
        repairRttMs = rttMs.coerceIn(1L, 1000L)
        repairJitterMs = jitterMs.coerceIn(0L, 100L)
    }
    fun resetRtt() { repairRttMs = 0L; repairJitterMs = 0L }
    fun deadlineNs(): Long = if (repairRttMs == 0L) DEADLINE_NS else
        (30L + repairRttMs + repairJitterMs * 2L).coerceIn(42L, 120L) * 1_000_000L

    // Earliest evidence of a gap, even when the first fragment arrives late.
    private fun gapStart(a: Assembly?): Long? {
        val first = partial.values.minOfOrNull { it.first }
        return if (a == null) first else if (first == null) a.first else minOf(a.first, first)
    }
    fun repairRequest(now: Long): Pair<Long, IntArray>? {
        if (repairRttMs == 0L || partial.isEmpty()) return null
        val a = partial[next]
        if (a != null && a.received == a.count) return null
        val first = gapStart(a) ?: return null
        val age = now - first
        if (age < 6_000_000L) return null
        // RSP_SMOOTH_RX_V1: a large picture can be actively arriving for longer
        // than 6 ms. Don't resend its not-yet-sent tail. A later picture or
        // a full 12 ms without novel fragments is evidence of a real gap.
        if (a != null && partial.lastKey() == next && now-a.lastProgress < 12_000_000L)
            return null
        // Leave room for the response even when RTT varies. A retry must fit
        // inside the same deadline as the original request.
        val repairTimeNs = (repairRttMs + maxOf(4L, 2 * repairJitterMs)) * 1_000_000L
        if (deadlineNs() - age < repairTimeNs || a == null) return null
        if (lastNackId != next) {
            lastNackId = next
            nackAttempts = 0
        }
        if (nackAttempts >= 2) return null
        if (nackAttempts == 1 && now - lastNackAt < maxOf(16_000_000L, repairTimeNs)) return null

        val missing = a.seen.indices.asSequence().filter { !a.seen[it] }.take(33).toList().toIntArray()
        if (missing.isEmpty() || missing.size > 32) return null
        nackAttempts++
        lastNackAt = now
        return Pair(next, missing)
    }

    fun poll(now: Long): HybridPicture? {
        while (partial.isNotEmpty()) {
            val a = partial[next]
            if (a != null && a.received == a.count) {
                partial.remove(next)
                next++
                return HybridPicture(a.id, a.pts, a.width, a.height, a.key, a.bytes)
            }
            // Missing frame or fragment: never wait indefinitely for retransmits.
            val first = if (repairRttMs > 0L) (gapStart(a) ?: return null)
                else (a?.first ?: partial.firstEntry().value.first)
            // A complete newer IDR is a safe recovery point, unlike an
            // arbitrary dependent picture. Do not wait for an obsolete gap.
            if (repairRttMs > 0L && now-first >= 20_000_000L) {
                val idr = partial.values.firstOrNull { it.id > next && it.key && it.received == it.count }
                if (idr != null) {
                    expired += idr.id - next
                    next = idr.id
                    partial.headMap(next).clear()
                    continue
                }
            }
            if (now - first < deadlineNs()) return null
            partial.remove(next)
            expired++
            next++
        }
        return null
    }
}

// A deterministic cross-language-format check, executed only when starting
// a hybrid receiver. Exercises out-of-order data, single-fragment FEC and expiry.
internal fun hybridVideoSelfTest() {
    rs2VideoSelfTest()
    adaptiveVideoSelfTest()
    val data = ByteArray(1300) { (it % 251).toByte() }
    fun packet(id: Int, index: Int, parity: Boolean): DatagramPacket {
        val n = if (index == 0) 1168 else 132
        val result = ByteArray(32 + n)
        val h = ByteBuffer.wrap(result).order(ByteOrder.BIG_ENDIAN)
        h.putInt(if (parity) HybridVideoAssembler.PARITY else HybridVideoAssembler.DATA)
        h.putInt(id).putLong(id.toLong()).putShort(index.toShort()).putShort(2.toShort())
        h.putInt(data.size).putShort(1280.toShort()).putShort(720.toShort()).put(1.toByte())
        if (parity) {
            for (j in 0 until n) result[32+j] =
                (data[j].toInt() xor (if (j < 132) data[1168+j].toInt() else 0)).toByte()
        } else System.arraycopy(data, index*1168, result, 32, n)
        return DatagramPacket(result, result.size)
    }
    val a = HybridVideoAssembler()
    a.accept(packet(0,1,false),0)
    a.accept(packet(0,0,true),1)
    check(a.poll(2)?.bytes?.contentEquals(data) == true && a.recovered == 1L)
    a.accept(packet(2,0,false),3)
    a.accept(packet(2,1,false),4)
    check(a.poll(5) == null)
    check(a.poll(HybridVideoAssembler.DEADLINE_NS+4)?.id == 2L && a.expired == 1L)
}

// Compact cross-language format checks at session start. Exhaustive burst
// tests are done offline; these exercise actual Android packet parsing.
private fun rs2VideoSelfTest() {
    check(Rs2Field.mul(2,0x80) == 0x1d && Rs2Field.mul(3,0x80) == 0x9d)
    val payload = ByteArray(2 * 1168 + 37) { ((it*13+7)%251).toByte() }
    fun packet(index: Int, magic: Int): DatagramPacket {
        val isData = magic == HybridVideoAssembler.DATA
        val n = if (isData && index == 2) 37 else 1168
        val result = ByteArray(32+n)
        ByteBuffer.wrap(result).order(ByteOrder.BIG_ENDIAN)
            .putInt(magic).putInt(0).putLong(0L).putShort(index.toShort()).putShort(3.toShort())
            .putInt(payload.size).putShort(1280.toShort()).putShort(720.toShort()).put(1.toByte())
        if (isData) {
            System.arraycopy(payload,index*1168,result,32,n)
        } else {
            for (i in 0..2) {
                val len = if (i == 2) 37 else 1168
                for (j in 0 until len) {
                    val byte = payload[i*1168+j].toInt() and 255
                    val value = if (magic == HybridVideoAssembler.PARITY) byte else Rs2Field.mul(i+1,byte)
                    result[32+j] = (result[32+j].toInt() xor value).toByte()
                }
            }
        }
        return DatagramPacket(result,result.size)
    }
    val first = packet(0,HybridVideoAssembler.DATA)
    val middle = packet(1,HybridVideoAssembler.DATA)
    val tail = packet(2,HybridVideoAssembler.DATA)
    val p = packet(0,HybridVideoAssembler.PARITY)
    val q = packet(0,HybridVideoAssembler.PARITY_Q)
    fun verify(packets: List<DatagramPacket>, repaired: Long) {
        val a = HybridVideoAssembler()
        packets.forEachIndexed { i, value -> a.accept(value,i.toLong()) }
        check(a.poll(10)?.bytes?.contentEquals(payload) == true && a.recovered == repaired)
    }
    verify(listOf(middle,p,q),2L)       // two missing data, including short last fragment
    verify(listOf(q,tail,p),2L)         // Q arrives before P; burst/reorder safe
    verify(listOf(first,q,tail),1L)     // missing P and one data packet, Q alone
    verify(listOf(first,p,middle),1L)   // old XOR packet format remains compatible
    val broken = HybridVideoAssembler()
    broken.accept(first,0)
    broken.accept(q,1)
    check(broken.poll(2) == null)
    check(broken.poll(HybridVideoAssembler.DEADLINE_NS+2) == null && broken.expired == 1L)
}


// Exercise missing-fragment requests, deadlines, complete-IDR catchup.
private fun adaptiveVideoSelfTest() {
    val h = HybridVideoAssembler
    fun packet(id: Int, index: Int, count: Int, key: Boolean = false): DatagramPacket {
        val size = count*h.PAYLOAD
        val buffer = ByteBuffer.allocate(h.HEADER + h.PAYLOAD).order(ByteOrder.BIG_ENDIAN)
        buffer.putInt(h.DATA).putInt(id).putLong(id.toLong()).putShort(index.toShort())
            .putShort(count.toShort()).putInt(size).putShort(1280.toShort()).putShort(720.toShort())
            .put(if (key) 1.toByte() else 0.toByte())
        return DatagramPacket(buffer.array(),buffer.capacity())
    }
    val a = HybridVideoAssembler()
    val t = 1_000_000_000L
    a.updateRtt(8,2)
    check(a.deadlineNs() == 42_000_000L)
    a.accept(packet(0,0,2),t)
    check(a.repairRequest(t+5_000_000L) == null)
    check(a.repairRequest(t+7_000_000L) == null)
    val request = checkNotNull(a.repairRequest(t+12_000_000L))
    check(request.first == 0L && request.second.contentEquals(intArrayOf(1)))
    check(a.repairRequest(t+13_000_000L) == null)
    a.accept(packet(0,1,2),t+15_000_000L)
    check(a.poll(t+15_000_000L)?.id == 0L && a.expired == 0L)
    a.accept(packet(2,0,1),t+20_000_000L)
    check(a.repairRequest(t+27_000_000L)==null) // wholly missing AU: no useless metadata repair
    a.accept(packet(3,0,1,true),t+43_000_000L)
    check(a.poll(t+43_000_000L)?.id == 3L && a.expired == 2L)
    a.updateRtt(200,40)
    check(a.deadlineNs() == 120_000_000L)
    a.accept(packet(4,0,2),t+50_000_000L)
    check(a.repairRequest(t+65_000_000L) == null)
    a.resetRtt()
    check(a.deadlineNs() == h.DEADLINE_NS)

    // A large frame with ongoing progress must not trigger NACKs for
    // perfectly healthy trailing fragments, even over many tick calls.
    val healthy = HybridVideoAssembler()
    healthy.updateRtt(8,2)
    for (i in 0..15) {
        val now = t+i*1_000_000L
        healthy.accept(packet(0,i,16),now)
        check(healthy.repairRequest(now) == null)
    }
    check(healthy.poll(t+15_000_000L)?.id == 0L && healthy.expired == 0L)

    val gap = HybridVideoAssembler()
    gap.updateRtt(8,2)
    gap.accept(packet(0,0,3),t)
    gap.accept(packet(0,2,3),t+7_000_000L)
    check(gap.repairRequest(t+8_000_000L) == null)
    gap.accept(packet(1,0,1),t+9_000_000L)
    check(checkNotNull(gap.repairRequest(t+9_000_000L)).second.contentEquals(intArrayOf(1)))
    check(gap.repairRequest(t+19_000_000L) == null)
    check(gap.repairRequest(t+21_000_000L) == null)
    check(gap.repairRequest(t+22_000_000L) == null)
    gap.accept(packet(0,1,3),t+23_000_000L)
    check(gap.poll(t+23_000_000L)?.id == 0L)
    check(gap.poll(t+23_000_000L)?.id == 1L)
}


internal fun v4RepairSelfTest() {
    val h=HybridVideoAssembler
    fun packet(id:Int,index:Int,count:Int,key:Boolean=false):DatagramPacket {
        val b=ByteBuffer.allocate(h.HEADER+h.PAYLOAD)
        b.putInt(h.DATA).putInt(id).putLong(id*16667L).putShort(index.toShort())
            .putShort(count.toShort()).putInt(count*h.PAYLOAD).putShort(1280.toShort())
            .putShort(720.toShort()).put(if(key)1.toByte() else 0.toByte())
        return DatagramPacket(b.array(),b.capacity())
    }
    val t=1_000_000_000L
    // Missing more than the bounded repair budget must not produce a partial NACK.
    val large=HybridVideoAssembler()
    large.updateRtt(8,1)
    large.accept(packet(0,0,40),t)
    large.accept(packet(1,0,1,true),t+8_000_000L)
    check(large.repairRequest(t+10_000_000L)==null)
    check(large.poll(t+21_000_000L)?.id==1L)
    check(large.expired==1L)
    // A repairable gap must survive more than six subsequent frames.
    val window=HybridVideoAssembler()
    window.updateRtt(60,10)
    window.accept(packet(0,0,2),t)
    for(i in 1..8) window.accept(packet(i,0,1),t+i*8_000_000L)
    check(window.expired==0L && window.poll(t+64_000_000L)==null)
    window.accept(packet(0,1,2),t+70_000_000L)
    for(i in 0L..8L) check(window.poll(t+70_000_000L)?.id==i)
    // A retry targets only the fragments still missing.
    val gap=HybridVideoAssembler()
    gap.updateRtt(8,1)
    gap.accept(packet(0,0,3),t)
    gap.accept(packet(1,0,1),t+8_000_000L)
    check(gap.repairRequest(t+9_000_000L)?.second?.contentEquals(intArrayOf(1,2))==true)
    gap.accept(packet(0,2,3),t+24_000_000L)
    check(gap.repairRequest(t+25_000_000L)?.second?.contentEquals(intArrayOf(1))==true)
    check(gap.repairRequest(t+26_000_000L)==null)
    gap.accept(packet(0,1,3),t+27_000_000L)
    check(gap.poll(t+28_000_000L)?.id==0L)
    check(gap.poll(t+28_000_000L)?.id==1L)
}
