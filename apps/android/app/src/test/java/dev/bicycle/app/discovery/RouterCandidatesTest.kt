package dev.bicycle.app.discovery

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class RouterCandidatesTest {
    private fun candidate(
        name: String = "PC",
        endpoint: String = "http://192.168.1.10:8444",
        routerId: String = "r1",
        fingerprint: String = "sha256:aa",
        protocolVersion: Int = 2,
    ) = RouterCandidate(name, endpoint, routerId, fingerprint, protocolVersion)

    @Test
    fun merges_by_router_id_and_keeps_the_freshest_endpoint() {
        val first = candidate()
        val moved = candidate(endpoint = "http://192.168.1.11:8444")
        val list = RouterCandidates.merge(listOf(first), moved)
        assertEquals(1, list.size)
        assertEquals("http://192.168.1.11:8444", list[0].endpoint)
    }

    @Test
    fun a_resolve_without_txt_does_not_erase_identity() {
        val known = candidate()
        val bare = candidate(routerId = "", fingerprint = "", protocolVersion = 0, name = "")
        val list = RouterCandidates.merge(listOf(known), bare)
        assertEquals(1, list.size)
        assertEquals("r1", list[0].routerId)
        assertEquals("sha256:aa", list[0].fingerprint)
        assertEquals(2, list[0].protocolVersion)
        assertEquals("PC", list[0].name)
    }

    @Test
    fun distinct_routers_are_appended_and_removable() {
        val a = candidate()
        val b = candidate(endpoint = "http://192.168.1.20:8444", routerId = "r2")
        val list = RouterCandidates.merge(RouterCandidates.merge(emptyList(), a), b)
        assertEquals(2, list.size)
        assertFalse(RouterCandidates.sameRouter(a, b))
        assertEquals(1, RouterCandidates.remove(list, a).size)
        assertFalse(RouterCandidates.remove(list, a).any { it.endpoint == a.endpoint })
    }

    @Test
    fun same_router_falls_back_to_the_endpoint() {
        val a = candidate(routerId = "")
        val b = candidate(routerId = "")
        assertTrue(RouterCandidates.sameRouter(a, b))
        assertFalse(RouterCandidates.sameRouter(a, b.copy(endpoint = "http://192.168.1.30:8444")))
    }
}
