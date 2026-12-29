package com.example.velora

import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Test

class TcpOutputPumpTest {
    @Test fun outputsWhileReceiverIsIdleAndStopsBeforeReset() {
        val ready = LinkedBlockingQueue<Int>()
        val shown = LinkedBlockingQueue<Int>()
        val pump = TcpOutputPump {
            ready.poll(10, TimeUnit.MILLISECONDS)?.let { shown.add(it) }
        }
        try {
            // No subsequent input or network timeout to trigger a drain.
            repeat(12) { ready.add(it) }
            repeat(12) { assertEquals(it, shown.poll(1, TimeUnit.SECONDS)) }
        } finally {
            pump.close()
        }
        ready.add(13)
        assertNull(shown.poll(50, TimeUnit.MILLISECONDS))
    }

    @Test fun surfacesCodecFailureToReceiver() {
        val entered = CountDownLatch(1)
        val failure = IllegalArgumentException("codec failed")
        val pump = TcpOutputPump {
            entered.countDown()
            throw failure
        }
        try {
            assertTrue(entered.await(1, TimeUnit.SECONDS))
        } finally {
            pump.close()
        }
        try {
            pump.checkHealth()
            fail("missing decoder failure")
        } catch (e: IllegalStateException) {
            assertSame(failure, e.cause)
        }
    }
}
