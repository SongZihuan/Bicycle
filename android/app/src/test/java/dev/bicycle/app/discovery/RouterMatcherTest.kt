package dev.bicycle.app.discovery

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class RouterMatcherTest {
    private fun candidate(id: String = "", fingerprint: String = "") = RouterCandidate(
        name = "Dev-PC",
        endpoint = "http://192.168.1.10:8444",
        routerId = id,
        fingerprint = fingerprint,
        protocolVersion = 1,
    )

    @Test
    fun matches_router_id() {
        assertTrue(RouterMatcher.matches(candidate(id = "r1"), "r1", ""))
    }

    @Test
    fun rejects_other_router_id() {
        assertFalse(RouterMatcher.matches(candidate(id = "r2"), "r1", ""))
    }

    @Test
    fun matches_fingerprint_when_id_is_missing() {
        assertTrue(RouterMatcher.matches(candidate(fingerprint = "sha256:aa"), "", "sha256:aa"))
    }

    @Test
    fun explicit_id_mismatch_rejects_even_when_fingerprint_matches() {
        assertFalse(
            RouterMatcher.matches(
                candidate(id = "r2", fingerprint = "sha256:aa"),
                "r1",
                "sha256:aa",
            ),
        )
    }

    @Test
    fun unknown_identity_is_not_adopted() {
        assertFalse(RouterMatcher.matches(candidate(), "r1", "sha256:aa"))
    }
}
