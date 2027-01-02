package com.example.velora

import org.junit.Assert.assertTrue
import org.junit.Test

class FrameCadenceTraceTest {
    private val trace = FrameCadenceTrace().apply { reset(1) }

    private fun submit(id: Long, time: Long, outcome: FrameCadenceTrace.Outcome = FrameCadenceTrace.Outcome.SUBMITTED) {
        trace.input(id, time, time + 1000, 3)
        trace.output(id, time + 3000, outcome)
    }

    private fun expect(part: String) {
        val line = trace.summary()
        assertTrue(line, part in line)
    }

    @Test fun matchesByPtsEvenWhenCallbacksArriveInReverseOrder() {
        submit(500, 0)
        submit(700, 16000000)
        trace.rendered(1, 700, 18000000)
        trace.rendered(1, 500, 1000000)
        expect("matched=2 unmatched=0")
        expect("queue=1/1 decode=2/2")
        expect("pairs=1 output=16000/16000 render=17000/17000")
    }

    @Test fun rejectsStaleCodecAndDoesNotInferDrops() {
        submit(1, 0)
        trace.reset(2)
        submit(1, 0)
        trace.rendered(1, 1, 5000)
        expect("frames=1 matched=0 unmatched=1 invalid=0 pacing=0")
        expect("render=unknown")
    }

    @Test fun missingCallbacksAndDropsBreakPairs() {
        submit(1, 0)
        trace.rendered(1, 1, 5000)
        submit(2, 6000, FrameCadenceTrace.Outcome.INVALID)
        submit(3, 12000, FrameCadenceTrace.Outcome.PACING)
        submit(4, 18000)
        submit(5, 24000)
        trace.rendered(1, 5, 30000)
        expect("matched=2 unmatched=1 invalid=1 pacing=1")
        expect("pairs=0")
    }

    @Test fun handlesEarlyAndDuplicateCallbacks() {
        trace.input(4, 0, 1000, 0)
        trace.rendered(1, 4, 4000)
        trace.rendered(1, 4, 8000)
        trace.output(4, 3000, FrameCadenceTrace.Outcome.SUBMITTED)
        expect("matched=1 unmatched=0")
        submit(4, 9000)
        expect("matched=0 unmatched=1")
    }

    @Test fun evictsOldFramesAndUsesNearestRank() {
        var t = 0L
        for (i in 0L..120L) {
            t += i * 1000
            submit(i, t)
            trace.rendered(1, i, t + 5000)
        }
        expect("frames=120 matched=120")
        expect("pairs=119 output=61/115 render=61/115")
    }
}
