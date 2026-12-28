package com.smallthingz.centeral

import android.app.Application
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import java.util.concurrent.FutureTask

/** No effect adapter deliberately cannot create a grant or publish anything.
 * Pure FGS owner lifecycle, not a Binder or native transport proof. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], manifest = Config.NONE, application = Application::class)
class MyFmUploadRootReviewOwnerTest {
    private val account = "a".repeat(64)
    private val owner = LocalProviderOwner(account, "b".repeat(64))
    private val principal = LocalPackagePrincipal(MYFM_UPLOAD_PACKAGE, 12345, setOf(MYFM_UPLOAD_SIGNER_SHA256))

    private val endpoint=MyFmUploadEndpointIdentity(principal,
        android.content.ComponentName(MYFM_UPLOAD_PACKAGE,"dev.myfm.centeral.LinkedUploadProvider"),"1".repeat(64))
    private class NoEffects : MyFmUploadRootReviewNative {
        var entered = 0
        override fun reviewTargets(owner: MyFmUploadHostSession.Capture): List<MyFmUploadReviewTargetFacts> {
            entered++; error("No effect adapter")
        }
        override fun prepare(owner: MyFmUploadHostSession.Capture, attempt: String,
            target: MyFmUploadReviewTargetFacts, profile: MyFmUploadProfile): MyFmUploadApproval {
            entered++; error("No effect adapter")
        }
        override fun finalizeOriginal(owner: MyFmUploadHostSession.Capture, attempt: String,
            original: MyFmUploadApproval, grant: String, facts: MyFmUploadGrantFacts,
            endpoint: MyFmUploadEndpointIdentity): MyFmUploadRegistrationReceipt {
            entered++; error("No effect adapter")
        }
        override fun observeOriginal(owner:MyFmUploadHostSession.Capture,attempt:String,original:MyFmUploadApproval,
            grant:String,facts:MyFmUploadGrantFacts,endpoint:MyFmUploadEndpointIdentity):MyFmUploadRegistrationReceipt? {
            entered++; error("No effect adapter")
        }
        override fun withdrawOriginal(owner:MyFmUploadHostSession.Capture,draft:String,grant:String,rootIdentity:String,
            approval:MyFmUploadApproval):MyFmUploadWithdrawalReceipt {entered++;error("No effect adapter")}
        override fun withdrawalStatus(owner:MyFmUploadHostSession.Capture,draft:String,grant:String,rootIdentity:String,
            approval:MyFmUploadApproval):MyFmUploadWithdrawalReceipt? {entered++;error("No effect adapter")}
        override fun retire(owner: MyFmUploadHostSession.Capture, attempt: String) {
            entered++; error("No effect adapter")
        }
    }

    private fun <T> worker(block: () -> T): T {
        val task = FutureTask(java.util.concurrent.Callable { block() })
        Thread(task, "owned-root-review-fixture").start()
        return task.get()
    }

    // Direct real controller, no-effect adapter. Actual atomic FGS attach
    // requires native scalar stop and is qualified separately, not simulated.
    @Test fun sameAccountAbaRejectsStaleOriginalController() {
        val effects=NoEffects();val session=MyFmUploadHostSession({owner},{},{})
        val app=RuntimeEnvironment.getApplication()
        session.accountChanged(account,1)
        val original=worker{requireNotNull(session.capture())}
        val controller=MyFmUploadRootReviewController(app,session,original,effects)
        session.accountChanged(null,2);session.accountChanged(account,3)
        val fresh=worker{requireNotNull(session.capture())}
        worker{assertThrows(IllegalStateException::class.java){controller.targets(endpoint)}}
        val next=MyFmUploadRootReviewController(app,session,fresh,effects)
        assertNotSame(controller,next);assertEquals(0,effects.entered)
        session.close();controller.stopAdmission();next.stopAdmission()
    }

    @Test fun packageAndNativeReplacementRejectOriginalCapture(){
        val effects=NoEffects();var native=owner
        val session=MyFmUploadHostSession({native},{},{})
        val app=RuntimeEnvironment.getApplication()
        session.accountChanged(account,7)
        val capture=worker{requireNotNull(session.capture())}
        val original=MyFmUploadRootReviewController(app,session,capture,effects)
        session.packageChanged()
        val replacement=worker{requireNotNull(session.capture())}
        val next=MyFmUploadRootReviewController(app,session,replacement,effects)
        native=LocalProviderOwner(account,"c".repeat(64))
        worker{
            assertThrows(IllegalStateException::class.java){session.requireOwner(replacement)}
            assertThrows(IllegalStateException::class.java){original.targets(endpoint)}
            assertThrows(IllegalStateException::class.java){next.targets(endpoint)}
        }
        assertEquals(0,effects.entered);session.close()
    }

    @Test fun fgsCloseAndForeignCaptureRejectBeforeEffect(){
        val effects=NoEffects();var retirement:MyFmUploadHostSession?=null
        val session=MyFmUploadHostSession({owner},{retirement=it},{})
        val foreign=MyFmUploadHostSession({owner},{},{})
        val app=RuntimeEnvironment.getApplication()
        session.accountChanged(account,7);foreign.accountChanged(account,7)
        val other=worker{requireNotNull(foreign.capture())}
        val original=worker{requireNotNull(session.capture())}
        val wrong=MyFmUploadRootReviewController(app,session,other,effects)
        val controller=MyFmUploadRootReviewController(app,session,original,effects)
        worker{assertThrows(IllegalStateException::class.java){wrong.targets(endpoint)}}
        session.close();assertSame(session,retirement)
        worker{
            assertThrows(IllegalStateException::class.java){controller.targets(endpoint)}
            controller.stopAdmission();controller.settleOriginals()
        }
        assertEquals(0,effects.entered);foreign.close()
    }
}
