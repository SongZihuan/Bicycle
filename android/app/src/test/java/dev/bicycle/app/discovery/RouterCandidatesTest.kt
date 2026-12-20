package dev.bicycle.app.discovery

import org.junit.Assert.assertEquals
import org.junit.Test

class RouterCandidatesTest {
    private fun candidate(
        endpoint: String,
        routerId: String = "",
    ) = RouterCandidate(
        name = "Dev-PC",
        endpoint = endpoint,
        routerId = routerId,
        fingerprint = "",
        protocolVersion = 1,
    )

    @Test
    fun appends_unknown_routers() {
        val list = RouterCandidates.merge(emptyList(), candidate("http://10.0.0.1:8444", "r1"))
        val merged = RouterCandidates.merge(list, candidate("http://10.0.0.2:8444", "r2"))
        assertEquals(2, merged.size)
        assertEquals(listOf("r1", "r2"), merged.map { it.routerId })
    }

    @Test
    fun repeated_report_updates_instead_of_duplicating() {
        val first = candidate("http://10.0.0.1:8444", "r1")
        val list = RouterCandidates.merge(emptyList(), first)
        val merged = RouterCandidates.merge(list, first)
        assertEquals(1, merged.size)
        assertEquals(first, merged.single())
    }

    @Test
    fun same_router_at_a_new_address_replaces_the_old_endpoint() {
        val list = RouterCandidates.merge(
            emptyList(),
            candidate("http://10.0.0.1:8444", "r1"),
        )
        // DHCP moved the PC: same identity, new address.
        val moved = candidate("http://10.0.0.9:8444", "r1")
        val merged = RouterCandidates.merge(list, moved)
        assertEquals(1, merged.size)
        assertEquals("http://10.0.0.9:8444", merged.single().endpoint)
    }

    @Test
    fun endpoints_are_matched_when_the_id_is_unknown() {
        val list = RouterCandidates.merge(emptyList(), candidate("http://10.0.0.1:8444"))
        val merged = RouterCandidates.merge(
            list,
            candidate("http://10.0.0.1:8444", "r1"),
        )
        assertEquals(1, merged.size)
        assertEquals("r1", merged.single().routerId)
    }

    @Test
    fun remove_drops_only_the_retracted_endpoint() {
        val a = candidate("http://10.0.0.1:8444", "r1")
        val b = candidate("http://10.0.0.2:8444", "r2")
        val list = listOf(a, b)
        assertEquals(listOf(b), RouterCandidates.remove(list, a))
        assertEquals(list, RouterCandidates.remove(list, candidate("http://10.0.0.3:8444")))
    }
}
