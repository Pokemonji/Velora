package com.example.velora

import java.net.DatagramPacket
import java.nio.ByteBuffer
import org.junit.Assert.assertEquals
import org.junit.Test

class UdpRecoveryTest {
    private fun fragment(id: Int, index: Int, key: Boolean): DatagramPacket {
        val h = HybridVideoAssembler
        val b = ByteBuffer.allocate(h.HEADER + h.PAYLOAD)
        b.putInt(h.DATA).putInt(id).putLong(id.toLong()).putShort(index.toShort())
            .putShort(2).putInt(2 * h.PAYLOAD).putShort(1280).putShort(720)
            .put(if (key) 1.toByte() else 0.toByte())
        return DatagramPacket(b.array(), b.capacity())
    }

    private data class Trace(val nacks: Int, val requests: List<Int>, val resumedMs: Int?)

    // One IDR at t=0. The sender can force another at 350 ms, arriving
    // 20 ms later. Keep the stream idle between pictures to isolate timers.
    private fun replay(
        missing: Boolean,
        repairAfterRequest: Int? = null,
        idr: Boolean = true,
        rttMs: Long = 8,
    ): Trace {
        val assembler = HybridVideoAssembler()
        assembler.updateRtt(rttMs, 2)
        val queue = HybridDecodeQueue()
        val gate = KeyframeRequestGate()
        val requests = mutableListOf<Int>()
        var resumed: Int? = null
        var nacks = 0
        var expired = 0L
        for (ms in 0..600) {
            val now = 1_000_000_000L + ms * 1_000_000L
            fun send(id: Int, index: Int) = assembler.accept(fragment(id, index, id != 1), now)
            when (ms) {
                0 -> { send(0, 0); send(0, 1) }
                10 -> { send(1, 0); if (!missing) send(1, 1) }
                30 -> if (repairAfterRequest == 1 && nacks == 1) send(1, 1)
                46 -> if (repairAfterRequest == 2 && nacks == 2) send(1, 1)
                370 -> if (idr && requests.isNotEmpty()) { send(2, 0); send(2, 1) }
            }
            val picture = assembler.poll(now)
            if (assembler.expired != expired) {
                queue.loss()
                expired = assembler.expired
            }
            if (picture != null) {
                queue.offer(picture, now)
                if (queue.pollAt(now) != null && ms > 0) resumed = ms
            }
            assembler.repairRequest(now)?.let {
                check(it.first == 1L && it.second.contentEquals(intArrayOf(1)))
                nacks++
            }
            if (ms % 5 == 0 && gate.due(now, queue.snapshot().waitingForKey)) requests.add(ms)
        }
        return Trace(nacks, requests, resumed)
    }

    @Test fun clean() = assertEquals(Trace(0, emptyList(), 10), replay(false))
    @Test fun repaired() = assertEquals(Trace(1, emptyList(), 30), replay(true, repairAfterRequest = 1))
    @Test fun lostRepairRequestDoesNotForceAKeyframe() =
        assertEquals(Trace(2, emptyList(), 46), replay(true, repairAfterRequest = 2))

    @Test fun repairRetryMustFitBeforeDeadline() =
        assertEquals(Trace(1, listOf(90), 370), replay(true, rttMs = 35))

    @Test fun noDuplicateWhileHostIsCoolingDown() =
        assertEquals(Trace(2, listOf(65), 370), replay(true))
    @Test fun retryIfRefreshNeverArrives() =
        assertEquals(Trace(2, listOf(65, 565), null), replay(true, idr = false))

    @Test fun separateLossUsesOriginalCooldown() {
        val gate = KeyframeRequestGate()
        check(!gate.due(0, true))
        check(gate.due(10_000_000, true))
        check(!gate.due(20_000_000, false))
        check(!gate.due(30_000_000, true))
        check(!gate.due(259_000_000, true))
        check(gate.due(260_000_000, true))
    }

    @Test fun existingReceiverChecks() {
        hybridVideoSelfTest()
        v4RepairSelfTest()
        hybridDecodeQueueSelfTest()
    }
}
