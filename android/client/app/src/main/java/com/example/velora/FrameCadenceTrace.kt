package com.example.velora

// One window per codec / recovery epoch. PTS identifies a picture, never a clock offset.
internal class FrameCadenceTrace {
    enum class Outcome { SUBMITTED, INVALID, PACING }

    private data class Sample(
        val pts: Long, val arrival: Long, val input: Long, val depth: Int,
        var output: Long? = null, var outcome: Outcome? = null, var render: Long? = null
    )

    private var epoch = 0L
    private val frames = LinkedHashMap<Long, Sample>()
    private val ambiguous = mutableSetOf<Long>()

    @Synchronized fun reset(token: Long) {
        epoch = token
        frames.clear()
        ambiguous.clear()
    }

    @Synchronized fun input(pts: Long, arrival: Long, input: Long, depth: Int) {
        // An old callback cannot be disambiguated if two inputs share a PTS.
        if (frames.containsKey(pts)) ambiguous.add(pts)
        frames[pts] = Sample(pts, arrival, input, depth)
        if (frames.size > 120) {
            val oldest = frames.keys.first()
            frames.remove(oldest)
            ambiguous.remove(oldest)
        }
    }

    // Input and output are serialized on the codec handler. Render callbacks
    // arrive on a separate thread and may beat the output bookkeeping.
    @Synchronized fun output(pts: Long, nanos: Long, outcome: Outcome) {
        val frame = frames[pts] ?: return
        if (frame.output != null) return
        frame.output = nanos
        frame.outcome = outcome
    }

    @Synchronized fun rendered(token: Long, pts: Long, nanos: Long) {
        if (epoch != token) return
        val frame = frames[pts] ?: return
        if (frame.render == null) frame.render = nanos
    }

    fun summary(): String {
        // Keep sorting and formatting off the callback lock.
        val window = synchronized(this) {
            frames.values.map { if (it.pts in ambiguous) null else it.copy() }
        }
        val frames = window.filterNotNull()
        val wait = frames.map { it.input - it.arrival }
        val decode = frames.mapNotNull { f -> f.output?.minus(f.input) }
        val outputGaps = mutableListOf<Long>()
        val renderGaps = mutableListOf<Long>()
        var previous: Sample? = null
        var matched = 0
        for (frame in window) {
            if (frame == null || frame.outcome != Outcome.SUBMITTED ||
                frame.render == null || frame.output == null) {
                previous = null
                continue
            }
            matched++
            previous?.let {
                val outputGap = frame.output!! - it.output!!
                val renderGap = frame.render!! - it.render!!
                if (outputGap >= 0 && renderGap >= 0) {
                    outputGaps.add(outputGap)
                    renderGaps.add(renderGap)
                }
            }
            previous = frame
        }
        val invalid = frames.count { it.outcome == Outcome.INVALID }
        val pacing = frames.count { it.outcome == Outcome.PACING }
        val unmatched = window.size - matched - invalid - pacing
        return "frames=${window.size} matched=$matched unmatched=$unmatched invalid=$invalid pacing=$pacing " +
            "maxDepth=${frames.maxOfOrNull { it.depth } ?: 0} p50/p95(us) queue=${percentiles(wait)} " +
            "decode=${percentiles(decode)} pairs=${renderGaps.size} " +
            "output=${percentiles(outputGaps)} render=${percentiles(renderGaps)}"
    }

    private fun percentiles(values: List<Long>): String {
        val sorted = values.filter { it >= 0 }.sorted()
        if (sorted.isEmpty()) return "unknown"
        fun at(p: Int) = sorted[(sorted.size * p - 1) / 100] / 1000
        return "${at(50)}/${at(95)}"
    }
}
