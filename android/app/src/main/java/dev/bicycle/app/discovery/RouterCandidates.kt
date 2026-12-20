package dev.bicycle.app.discovery

/**
 * List bookkeeping for discovery results on the 配对与连接 page.
 *
 * The same router is reported repeatedly (mDNS re-resolve, a UDP offer every
 * two seconds) and can move to a new address (DHCP lease change). Entries are
 * folded by identity so the page shows one row per router with its freshest
 * endpoint instead of a growing list of stale duplicates.
 */
object RouterCandidates {
    /**
     * Replaces the entry for the same router, or appends [candidate].
     *
     * Identity is the router id when both sides know it; otherwise the
     * endpoint is the only thing we can compare.
     */
    fun merge(
        list: List<RouterCandidate>,
        candidate: RouterCandidate,
    ): List<RouterCandidate> {
        val index = list.indexOfFirst { sameRouter(it, candidate) }
        if (index < 0) return list + candidate
        val updated = list.toMutableList()
        updated[index] = candidate
        return updated
    }

    /** Drops a retracted candidate; unknown endpoints are ignored. */
    fun remove(
        list: List<RouterCandidate>,
        candidate: RouterCandidate,
    ): List<RouterCandidate> = list.filterNot { it.endpoint == candidate.endpoint }

    fun sameRouter(a: RouterCandidate, b: RouterCandidate): Boolean =
        (a.routerId.isNotEmpty() && a.routerId == b.routerId) || a.endpoint == b.endpoint
}
