package com.smallthingz.centeral

import org.junit.Assert.assertEquals
import org.junit.Assert.assertSame
import org.junit.Assert.assertThrows
import org.junit.Test

class ProviderCallPermissionTest {
    @Test
    fun deniedOrFailedPermissionCheckNeverEntersTheRequest() {
        for (failure in listOf(SecurityException("denied"), IllegalStateException("check unavailable"))) {
            var requests = 0
            val actual = assertThrows(failure.javaClass) {
                withProviderCallPermission(20001, 10001, { throw failure }) { requests++ }
            }
            assertSame(failure, actual)
            assertEquals(0, requests)
        }
    }

    @Test
    fun foreignGrantIsRecheckedAfterDenialRevocationAndRecovery() {
        var granted = false
        var checks = 0
        var requests = 0
        fun call(): String = withProviderCallPermission(20001, 10001, {
            checks++
            if (!granted) throw SecurityException("denied")
        }) {
            requests++
            "response-$requests"
        }
        assertThrows(SecurityException::class.java) { call() }
        granted = true
        assertEquals("response-1", call())
        granted = false
        assertThrows(SecurityException::class.java) { call() }
        granted = true
        assertEquals("response-2", call())
        assertEquals(4, checks)
        assertEquals(2, requests)
    }

    @Test
    fun sameUidNeedsNoSelfGrantAndDoesNotAuthorizeTheNextForeignCaller() {
        var checks = 0
        var requests = 0
        val enforce = { checks++; throw SecurityException("foreign grant absent") }
        assertEquals("local response", withProviderCallPermission(10001, 10001, enforce) {
            requests++
            "local response"
        })
        assertThrows(SecurityException::class.java) {
            withProviderCallPermission(20001, 10001, enforce) { requests++ }
        }
        assertEquals(1, checks)
        assertEquals(1, requests)
    }

    @Test
    fun admittedRequestFailureIsPreservedAndRetryRequiresANewGrantCheck() {
        val failure = IllegalStateException("request failed")
        var checks = 0
        var requests = 0
        val actual = assertThrows(IllegalStateException::class.java) {
            withProviderCallPermission(20001, 10001, { checks++ }) {
                requests++
                throw failure
            }
        }
        assertSame(failure, actual)
        assertEquals("retried response", withProviderCallPermission(20001, 10001, { checks++ }) {
            requests++
            "retried response"
        })
        assertEquals(2, checks)
        assertEquals(2, requests)
    }
}
