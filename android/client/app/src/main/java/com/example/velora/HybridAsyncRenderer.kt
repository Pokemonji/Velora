package com.example.velora

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.view.Surface
import java.nio.ByteBuffer
import java.util.ArrayDeque
import java.util.LinkedHashMap
import java.util.Locale
import java.util.concurrent.atomic.AtomicBoolean

// RSP_ASYNC_RENDER_V1. Only handlerThread owns the asynchronous MediaCodec.
// The network receiver never waits for a codec buffer or a display callback.
// RSP_SMOOTH_RX_V1: retain normal decoded bursts; schedule at full frame
// cadence. An intentional short reserve smooths arrival jitter, not a long FIFO.
// RSP_SETTINGS_V2: decoder and presentation policy shared by both transports.
internal data class DecodeSettings(val decoder: String="auto", val lowLatency: Boolean=true,
    val paced: Boolean=false, val refreshHint: Boolean=true)
// Capability check and codec preference share the same enumerator.
internal fun avcCandidates(mode:String, w:Int,h:Int,fps:Int=0,mbps:Int=0): List<MediaCodecInfo> {
    fun software(c:MediaCodecInfo) = if(Build.VERSION.SDK_INT>=29) c.isSoftwareOnly
        else c.name.startsWith("OMX.google.",true)||c.name.startsWith("c2.android.",true)
    return MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.filter { c ->
        !c.isEncoder && c.supportedTypes.any { it.equals("video/avc",true) } &&
        runCatching {
            val v=c.getCapabilitiesForType("video/avc").videoCapabilities ?: return@runCatching false
            v.isSizeSupported(w,h) && (fps==0 || v.areSizeAndRateSupported(w,h,fps.toDouble())) &&
                (mbps==0 || v.bitrateRange.contains(mbps*1_000_000))
        }.getOrDefault(false)
    }.sortedBy { if(mode=="software") !software(it) else software(it) }
}
internal data class NegotiatedDecoder(val name:String,val width:Int,val height:Int,val fps:Int,val mbps:Int)
internal fun configureAvc(settings:DecodeSettings,w:Int,h:Int,offer:NegotiatedDecoder?,configure:(MediaCodec,Boolean)->MediaCodec):MediaCodec {
    var last:Exception?=null
    val hint=offer?.takeIf{it.width==w&&it.height==h}
    val candidates=avcCandidates(settings.decoder,w,h,hint?.fps?:0,hint?.mbps?:0)
        .sortedBy{it.name!=hint?.name}
    for (info in candidates.take(8)) {
        for (low in if(settings.lowLatency) listOf(true,false) else listOf(false)) {
            try { return configure(MediaCodec.createByCodecName(info.name),low) }
            catch(e:Exception) {last=e}
        }
    }
    throw IllegalStateException("No usable H.264 decoder for ${w}x${h}: ${last?.message ?: "unsupported size"}",last)
}
internal class HybridPresentationPacer {
    private var lastTarget = Long.MIN_VALUE
    private var previousPts = Long.MIN_VALUE
    private val intervals = ArrayDeque<Long>()
    var rate = 60
        private set
    var measured = false
        private set
    var reanchors = 0L
        private set
    var leadNs = 0L
        private set

    fun target(pts: Long, now: Long): Long? {
        if (previousPts != Long.MIN_VALUE) {
            val delta = pts - previousPts
            if (delta in 6_000L..46_000L) {
                intervals.addLast(delta)
                if (intervals.size > 24) intervals.removeFirst()
                if (intervals.size >= 12) {
                    val sorted = intervals.sorted()
                    val observed = 1_000_000.0 / sorted[sorted.size / 2]
                    val nearest = listOf(24, 25, 30, 50, 60, 90, 120)
                        .minByOrNull { kotlin.math.abs(it - observed) } ?: 60
                    if (kotlin.math.abs(nearest - observed) <= nearest * 0.12) {
                        rate = nearest
                        measured = true
                    }
                }
            }
        }
        previousPts = pts
        val period = 1_000_000_000L / rate
        val reserve = minOf(12_000_000L, period * 3 / 4)
        val earliest = now + 1_000_000L
        val next = if (lastTarget == Long.MIN_VALUE) now + reserve else lastTarget + period
        // Never shorten the spacing to 0.8 frames: it can place two outputs
        // on the same display VSYNC. If our phase is late, re-anchor locally
        // instead of dropping the late decoded picture.
        val target = if (next < earliest) {
            reanchors++
            now + reserve
        } else next
        // At 60 Hz this admits three nearly simultaneous outputs, while
        // bounding queued presentation time to about three display periods.
        // Only excessive *future* backlog drops an already decoded output.
        if (target-now > 50_000_000L) return null
        lastTarget = target
        leadNs = target-now
        return target
    }
}

internal fun hybridPresentationSelfTest() {
    val t = 1_000_000_000L
    val p = HybridPresentationPacer()
    val period = 1_000_000_000L / 60
    // Regression: the previous 18 ms cap rejected the third decoded output.
    val burst = (0L..2L).map { checkNotNull(p.target(it * 16_667L, t+it*1_000_000L)) }
    check(burst.zipWithNext().all { (a,b) -> b-a == period })
    check(p.target(50_001L, t+3_000_000L) == null) // genuine excessive backlog
    // Repeated bursts are not permitted to accumulate latency.
    val repeat = HybridPresentationPacer()
    var last = Long.MIN_VALUE
    for (block in 0L..99L) for (i in 0L..2L) {
        val now = t+block*50_000_000L+i*1_000_000L
        val due = checkNotNull(repeat.target((block*3+i)*16_667L,now))
        check(due > last && due-now in 1_000_000L..50_000_000L)
        last = due
    }
    check(repeat.measured && repeat.rate == 60)
    val late = checkNotNull(repeat.target(300L*16_667L,t+5_300_000_000L))
    check(late in t+5_301_000_000L..t+5_350_000_000L && repeat.reanchors > 0)
    val slow = HybridPresentationPacer()
    for (i in 0..40) checkNotNull(slow.target(i * 33_333L, t + i * 33_333_000L))
    check(slow.measured && slow.rate == 30)
    // Variable cadence produces bounded delay instead of a runaway queue.
    val jittered = HybridPresentationPacer()
    val jitter = longArrayOf(0,4,9,2,17,1,3,6,0,5)
    var previous = Long.MIN_VALUE
    for (i in 0L..119L) {
        val now = t+i*16_667_000L+jitter[(i%10).toInt()]*1_000_000L
        val due = checkNotNull(jittered.target(i*16_667L,now))
        check(due > previous && due-now in 1_000_000L..50_000_000L)
        previous = due
    }
}

// RSP_PRESENTATION_V41: never retain output indices awaiting Choreographer.
internal data class PresentationDecision(val show:Boolean,val timestampNs:Long?=null)
internal class V41PresentationClock(fps:Int,timed:Boolean) {
    private val period=1_000_000_000L/fps.coerceIn(24,120)
    private val reserve=minOf(2_000_000L,period/4)
    private var due=Long.MIN_VALUE
    private var dropWindow=Long.MIN_VALUE
    private var drops=0
    var autoFallback=false
        private set

    fun choose(now:Long):PresentationDecision {
        if(!timedEnabled || autoFallback) return PresentationDecision(true)
        val target=if(due==Long.MIN_VALUE||due<now)now+reserve else due
        if(target-now>period+reserve){
            // Do not queue more than one display interval ahead. Only drop
            // already decoded frames; H.264 reference handling is unchanged.
            if(dropWindow==Long.MIN_VALUE||now-dropWindow>=500_000_000L){
                dropWindow=now;drops=0
            }
            if(++drops>=3){
                autoFallback=true
                return PresentationDecision(true)
            }
            return PresentationDecision(false)
        }
        due=target+period
        return PresentationDecision(true,target)
    }
    private val timedEnabled=timed
    fun resetTiming(){due=Long.MIN_VALUE;dropWindow=Long.MIN_VALUE;drops=0}
}
internal fun v41ClockSelfTest(){
    val start=1_000_000_000L
    val immediate=V41PresentationClock(60,false)
    repeat(100){check(immediate.choose(start)==PresentationDecision(true))}
    for(fps in listOf(24,30,50,60,90,120)){
        val period=1_000_000_000L/fps
        val steady=V41PresentationClock(fps,true)
        var last=Long.MIN_VALUE
        repeat(fps*4){i->
            val now=start+i*period
            val target=checkNotNull(steady.choose(now).timestampNs)
            check(target>last && target-now in 0..period+2_000_000L)
            last=target
        }
        check(!steady.autoFallback)
        steady.resetTiming()
        check(checkNotNull(steady.choose(start+10_000_000_000L).timestampNs)>last)
        val burst=V41PresentationClock(fps,true)
        check(burst.choose(start).show)
        check(burst.choose(start).show)
        check(!burst.choose(start).show)
        check(!burst.choose(start).show)
        check(burst.choose(start)==PresentationDecision(true))
        check(burst.autoFallback)
        burst.resetTiming()
        check(burst.choose(start+period)==PresentationDecision(true))
    }
}

internal data class HybridRenderSnapshot(
    val released: Long = 0,
    val resets: Long = 0,
    val pacingDrops: Long = 0,
    val hint: Int = 0,
    val name: String = "",
    val lowLatency: Boolean = false,
    val error: String? = null,
    val leadMs: Long = 0,
    val reanchors: Long = 0,
    val warmRecoveries:Long=0,
    val timedFallback:Boolean=false
)

private class HybridRenderTelemetry {
    private val lock = Any()
    private var state = HybridRenderSnapshot()
    private var epoch = 0L
    private var decoded = 0L
    private var callbacks = 0L
    private var callbackEnabled = false
    private var latencySum = 0.0
    private var latencyCount = 0L
    private var lastReport = System.nanoTime()
    private var lastRx = 0L
    private var lastDecoded = 0L
    private var lastReleased = 0L
    private var lastCallbacks = 0L
    private val arrivals = LinkedHashMap<Long, Long>()

    fun snapshot() = synchronized(lock) { state }
    fun reset() = synchronized(lock) {
        epoch++
        arrivals.clear()
        callbackEnabled = false
        state = state.copy(resets = state.resets + 1, name = "", lowLatency = false)
    }
    fun attach(token: Long, name: String, low: Boolean) = synchronized(lock) {
        epoch = token
        arrivals.clear()
        callbackEnabled = false
        state = state.copy(name = name, lowLatency = low)
    }
    fun callbacksEnabled(token: Long) = synchronized(lock) {
        if (epoch == token) callbackEnabled = true
        Unit
    }
    fun input(token: Long, pts: Long, arrival: Long) = synchronized(lock) {
        if (epoch == token) {
            arrivals[pts] = arrival
            while (arrivals.size > 120) arrivals.remove(arrivals.keys.first())
        }
        Unit
    }
    fun output(token: Long, pts: Long, shown: Boolean, droppedForPacing: Boolean,
        leadNs: Long, reanchored: Boolean) = synchronized(lock) {
        if (epoch == token) {
            decoded++
            if (shown) state = state.copy(released = state.released + 1,
                leadMs = leadNs / 1_000_000L,
                reanchors = state.reanchors + if (reanchored) 1 else 0)
            else arrivals.remove(pts)
            if (droppedForPacing) state = state.copy(pacingDrops = state.pacingDrops + 1)
        }
        Unit
    }
    fun rendered(token: Long, pts: Long, nanos: Long) = synchronized(lock) {
        if (epoch == token) {
            callbacks++
            val arrival = arrivals.remove(pts)
            if (arrival != null && nanos >= arrival && nanos-arrival < 5_000_000_000L) {
                latencySum += (nanos-arrival)/1_000_000.0
                latencyCount++
            }
        }
        Unit
    }
    fun hint(rate: Int) = synchronized(lock) { state = state.copy(hint = rate) }
    fun warmed()=synchronized(lock){state=state.copy(warmRecoveries=state.warmRecoveries+1)}
    fun switchedToImmediate()=synchronized(lock){state=state.copy(timedFallback=true)}
    fun fail(message: String) = synchronized(lock) { state = state.copy(error = message) }
    fun line(rx: Long): String = synchronized(lock) {
        val now = System.nanoTime()
        val seconds = ((now - lastReport) / 1_000_000_000.0).coerceAtLeast(0.001)
        val rxFps = (rx-lastRx)/seconds
        val decodedFps = (decoded-lastDecoded)/seconds
        val submittedFps = (state.released-lastReleased)/seconds
        val cb = if (callbackEnabled) String.format(Locale.US, "%.0f", (callbacks-lastCallbacks)/seconds) else "-"
        val latency = if (latencyCount > 0)
            String.format(Locale.US, "%.1f ms (%d samples)", latencySum/latencyCount, latencyCount) else "-"
        lastReport = now
        lastRx = rx
        lastDecoded = decoded
        lastReleased = state.released
        lastCallbacks = callbacks
        latencySum = 0.0
        latencyCount = 0L
        String.format(Locale.US, "RX %.0f | decode %.0f | submit %.0f | observed cb %s FPS\nPhone AU to render callback: %s", rxFps, decodedFps, submittedFps, cb, latency)
    }
}

internal class HybridAsyncRenderer(
    private val surface: Surface,
    private val queue: HybridDecodeQueue,
    private val videoSize: (Int, Int) -> Unit = { _, _ -> },
    private val settings: DecodeSettings = DecodeSettings(),
    private val offer: NegotiatedDecoder? = null
) {
    private val closing = AtomicBoolean(false)
    private val scheduled = AtomicBoolean(false)
    private val thread = HandlerThread("Velora-codec-events").apply { start() }
    private val handler = Handler(thread.looper)
    private val callbackThread = HandlerThread("Velora-present-stats").apply { start() }
    private val callbackHandler = Handler(callbackThread.looper)
    private val stats = HybridRenderTelemetry()

    // Enable before connecting with adb shell setprop log.tag.VeloraCadence DEBUG.
    // Only aggregate timings and counts go to logcat, never media or identifiers.
    private val trace = if (Log.isLoggable("VeloraCadence", Log.DEBUG)) FrameCadenceTrace() else null

    // Handler-owned fields. Stale callbacks from old codec instances are ignored.
    private var codec: MediaCodec? = null
    private var generation = -1L
    private var token = 0L
    private var width = 0
    private var height = 0
    private var lastId = -1L
    private var first: QueuedHybridPicture? = null
    private val clock=V41PresentationClock(offer?.fps?:60,settings.paced)
    private var currentSps:ByteArray?=null
    private var currentPps:ByteArray?=null
    private var lastInputPts=-1L
    private var minimumOutputPts=Long.MIN_VALUE
    private var lastHint = 0
    private var failures = 0
    private val inputs = ArrayDeque<Int>()

    fun snapshot(): HybridRenderSnapshot = stats.snapshot()
    fun metricsLine(received: Long): String {
        trace?.let { Log.d("VeloraCadence", it.summary()) }
        return stats.line(received)
    }
    fun start() {
        queue.setWakeListener { wake() }
        wake()
    }

    private fun wake() {
        if (closing.get() || !scheduled.compareAndSet(false, true)) return
        handler.post {
            scheduled.set(false)
            pumpSafely()
        }
    }

    private fun pumpSafely() {
        if (closing.get() || stats.snapshot().error != null) return
        try { pump() } catch (e: Exception) { recover(e) }
    }

    private fun releaseCodec(countReset: Boolean) {
        val old = codec
        codec = null
        currentSps=null;currentPps=null;lastInputPts=-1L;minimumOutputPts=Long.MIN_VALUE
        clock.resetTiming()
        first = null
        inputs.clear()
        lastId = -1L
        if (old != null) {
            if (countReset) stats.reset()
            try { old.stop() } catch (_: Exception) {}
            try { old.release() } catch (_: Exception) {}
        }
    }

    private fun recover(e: Exception) {
        if (closing.get()) return
        android.util.Log.w("VeloraAsync", "Decoder recovery", e)
        queue.codecFailed(generation)
        releaseCodec(true)
        failures++
        if (failures >= 3) stats.fail("Asynchronous decoder failed repeatedly: ${e.message ?: e.javaClass.simpleName}")
        else wake()
    }

    // Reuse a healthy codec after network loss if the complete new IDR has
    // identical parameter sets and a strictly newer presentation timestamp.
    // IDR cuts H.264 reference dependencies; stale output is filtered by PTS.
    private fun resume(item:QueuedHybridPicture):Boolean{
        val p=item.picture
        if(codec==null||!p.key||p.width!=width||p.height!=height||p.pts<=lastInputPts)return false
        val nals=splitNals(p.bytes)
        val sps=nals.firstOrNull{it.size>4&&(it[4].toInt()and 31)==7}?:return false
        val pps=nals.firstOrNull{it.size>4&&(it[4].toInt()and 31)==8}?:return false
        if(currentSps?.contentEquals(sps)!=true||currentPps?.contentEquals(pps)!=true)return false
        generation=item.generation
        minimumOutputPts=p.pts
        lastId=-1L
        first=item
        clock.resetTiming()
        trace?.reset(token)
        stats.warmed()
        return true
    }
    private fun codecCallback(): MediaCodec.Callback = object : MediaCodec.Callback() {
        override fun onInputBufferAvailable(owner: MediaCodec, index: Int) {
            if (closing.get() || owner !== codec) return
            inputs.addLast(index)
            pumpSafely()
        }
        override fun onOutputBufferAvailable(owner: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
            if (closing.get() || owner !== codec) return
            try {
                val outputNs = if (trace != null) System.nanoTime() else 0L
                val config = (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                val emptyEnd = (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0 && info.size == 0
                if (config || emptyEnd) {
                    owner.releaseOutputBuffer(index, false)
                    return
                }
                val valid=queue.isGenerationCurrent(generation)&&surface.isValid&&info.presentationTimeUs>=minimumOutputPts
                if(!valid){
                    owner.releaseOutputBuffer(index,false)
                    trace?.output(info.presentationTimeUs, outputNs, FrameCadenceTrace.Outcome.INVALID)
                    stats.output(token,info.presentationTimeUs,false,false,0L,false)
                }else{
                    val now=System.nanoTime()
                    val decision=clock.choose(now)
                    val timestamp=decision.timestampNs
                    if(clock.autoFallback && !stats.snapshot().timedFallback){
                        android.util.Log.w("VeloraAsync","Timed presentation overloaded; using immediate output")
                        stats.switchedToImmediate()
                    }
                    // Release every valid index directly in its callback.
                    // No handler-owned decoded buffer queue or VSYNC dependency.
                    if(!decision.show) owner.releaseOutputBuffer(index,false)
                    else if(timestamp==null) owner.releaseOutputBuffer(index,now)
                    else owner.releaseOutputBuffer(index,timestamp)
                    trace?.output(info.presentationTimeUs, outputNs,
                        if (decision.show) FrameCadenceTrace.Outcome.SUBMITTED else FrameCadenceTrace.Outcome.PACING)
                    stats.output(token,info.presentationTimeUs,decision.show,!decision.show,
                        if(timestamp==null)0L else (timestamp-now).coerceAtLeast(0L),false)
                    if(decision.show)failures=0
                }
            } catch (e: Exception) { recover(e) }
        }
        override fun onError(owner: MediaCodec, error: MediaCodec.CodecException) {
            if (!closing.get() && owner === codec) recover(error)
        }
        override fun onOutputFormatChanged(owner: MediaCodec, format: MediaFormat) {
            if (owner === codec) android.util.Log.i("VeloraAsync", "Format: $format")
        }
    }

    private fun begin(item: QueuedHybridPicture) {
        val p = item.picture
        // Each new reference chain must start with an independently decodable IDR.
        require(p.key) { "Missing recovery IDR" }
        releaseCodec(true)
        generation = item.generation
        val nals = splitNals(p.bytes)
        val sps = requireNotNull(nals.firstOrNull { it.size > 4 && (it[4].toInt() and 31) == 7 })
        val pps = requireNotNull(nals.firstOrNull { it.size > 4 && (it[4].toInt() and 31) == 8 })
        fun configure(c: MediaCodec, lowRequested: Boolean): MediaCodec {
            try {
                val format = MediaFormat.createVideoFormat("video/avc", p.width, p.height)
                format.setInteger(MediaFormat.KEY_FRAME_RATE, offer?.fps ?: 60)
                if (Build.VERSION.SDK_INT >= 23) format.setInteger(MediaFormat.KEY_OPERATING_RATE, offer?.fps ?: 60)
                format.setByteBuffer("csd-0", ByteBuffer.wrap(sps))
                format.setByteBuffer("csd-1", ByteBuffer.wrap(pps))
                format.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, (p.bytes.size*2).coerceIn(262144,4194304))
                val low = Build.VERSION.SDK_INT >= 30 && lowRequested && runCatching {
                    c.codecInfo.getCapabilitiesForType("video/avc")
                        .isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)
                }.getOrDefault(false)
                if (low && Build.VERSION.SDK_INT >= 30) format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                val newToken = ++token
                c.setCallback(codecCallback(), handler)
                c.configure(format, surface, null, 0)
                trace?.reset(newToken)
                stats.attach(newToken, c.name, low)
                try {
                    c.setOnFrameRenderedListener({ _, pts, nanos ->
                        trace?.rendered(newToken, pts, nanos)
                        stats.rendered(newToken, pts, nanos)
                    }, callbackHandler)
                    stats.callbacksEnabled(newToken)
                } catch (_: Exception) {}
                c.start()
                return c
            } catch (e: Exception) {
                try { c.release() } catch (_: Exception) {}
                throw e
            }
        }
        val selected = configureAvc(settings,p.width,p.height,offer,::configure)
        codec = selected
        width = p.width
        height = p.height
        videoSize(width, height)
        first = item
        currentSps=sps;currentPps=pps
        minimumOutputPts=p.pts
        clock.resetTiming()
        if(settings.refreshHint&&Build.VERSION.SDK_INT>=30){
            val rate=offer?.fps?:60
            if(lastHint!=rate) {
                try{surface.setFrameRate(rate.toFloat(),Surface.FRAME_RATE_COMPATIBILITY_FIXED_SOURCE);stats.hint(rate)}catch(_:Exception){}
                lastHint=rate
            }
        }
    }

    private fun pump() {
        while (!closing.get()) {
            val current = codec
            if (current == null || !queue.isGenerationCurrent(generation)) {
                val item = queue.pollAt(System.nanoTime()) ?: return
                if (!queue.isCurrent(item)) continue
                if(resume(item))continue
                begin(item)
                // Newly configured codec announces input indices asynchronously.
                return
            }
            if (inputs.isEmpty()) return
            val item = first?.also { first = null } ?: queue.pollAt(System.nanoTime()) ?: return
            if (!queue.isCurrent(item)) continue
            val p = item.picture
            if (item.generation != generation || p.width != width || p.height != height) {
                if (p.key) { if(resume(item))continue;begin(item);return }
                queue.decoderFailed(item)
                continue
            }
            if (lastId >= 0 && p.id != lastId + 1) {
                if (p.key) { if(resume(item))continue;begin(item);return }
                queue.decoderFailed(item)
                continue
            }
            val index = inputs.removeFirst()
            val buffer = requireNotNull(current.getInputBuffer(index))
            require(buffer.capacity() >= p.bytes.size) { "Decoder input buffer too small" }
            buffer.clear()
            buffer.put(p.bytes)
            stats.input(token, p.pts, item.arrivalNanos)
            trace?.input(p.pts, item.arrivalNanos, System.nanoTime(), queue.snapshot().depth)
            current.queueInputBuffer(index, 0, p.bytes.size, p.pts, 0)
            lastId = p.id
            lastInputPts=p.pts
        }
    }

    fun close() {
        if (!closing.compareAndSet(false, true)) return
        queue.setWakeListener(null)
        handler.post {
            releaseCodec(false)
            if (Build.VERSION.SDK_INT >= 30 && lastHint != 0) {
                try { surface.setFrameRate(0f, Surface.FRAME_RATE_COMPATIBILITY_DEFAULT) } catch (_: Exception) {}
            }
            callbackThread.quitSafely()
            thread.quitSafely()
        }
        try { thread.join(1500); callbackThread.join(500) }
        catch (_: InterruptedException) { Thread.currentThread().interrupt() }
    }

    private fun splitNals(bytes: ByteArray): List<ByteArray> {
        val starts = mutableListOf<Pair<Int, Int>>()
        var i = 0
        while (i + 2 < bytes.size) {
            val len = when {
                bytes[i] == 0.toByte() && bytes[i+1] == 0.toByte() &&
                    i+3 < bytes.size && bytes[i+2] == 0.toByte() && bytes[i+3] == 1.toByte() -> 4
                bytes[i] == 0.toByte() && bytes[i+1] == 0.toByte() && bytes[i+2] == 1.toByte() -> 3
                else -> 0
            }
            if (len == 0) i++ else { starts.add(i to i+len); i += len }
        }
        return starts.mapIndexedNotNull { index, start ->
            val end = starts.getOrNull(index+1)?.first ?: bytes.size
            if (end <= start.second) null else byteArrayOf(0,0,0,1) + bytes.copyOfRange(start.second, end)
        }
    }
}
