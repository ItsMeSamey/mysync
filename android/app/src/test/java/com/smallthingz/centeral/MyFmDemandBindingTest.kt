// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

import android.app.Application
import android.content.Context
import android.content.pm.ApplicationInfo
import android.content.pm.PackageInfo
import android.content.pm.ServiceInfo
import android.content.pm.Signature
import android.content.pm.SigningInfo
import android.os.Handler
import android.os.Looper
import android.os.Messenger
import android.os.Process
import android.os.UserManager
import com.smallthingz.mysync.client.Identity
import com.smallthingz.mysync.client.LinkedHostBinding as Wire
import org.junit.*
import org.junit.Assert.*
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowBinder
import java.security.cert.CertificateFactory

/** Actual outgoing framework bind and Messenger receipts with synthetic
 * installed MyFM metadata and refusing fixture service. No native pending
 * event, host claim, or user service is mocked as successful. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk=[35],manifest=Config.NONE,packageName="com.smallthingz.centeral",application=Application::class)
class MyFmDemandBindingTest {
    private val app get()=RuntimeEnvironment.getApplication() as Application
    private val uid get()=(Process.myUid()/100_000)*100_000+12345
    private val cert by lazy{
        Signature(requireNotNull(javaClass.getResourceAsStream("/centeral-release-public-cert.pem")).use{
            CertificateFactory.getInstance("X.509").generateCertificate(it).encoded
        })
    }
    private val demand=Wire.Demand("d".repeat(32),Identity("a".repeat(64),"b".repeat(64),"c".repeat(64)))
    private val commands=mutableListOf<Wire.Command>()
    private val results=mutableListOf<Wire.Receipt>()
    private lateinit var binding:MyFmDemandBinding
    private lateinit var fake:Messenger
    private var ownerLive=true
    @Suppress("DEPRECATION")
    private fun info(name:String,actualUid:Int,updated:Long,signs:Array<Signature>)=PackageInfo().apply{
        packageName=name;firstInstallTime=1000;lastUpdateTime=updated;setLongVersionCode(18)
        applicationInfo=ApplicationInfo().apply{
            packageName=name;uid=actualUid;enabled=true;targetSdkVersion=35;sourceDir="/owned-fixture/$name/base.apk"
        }
        requestedPermissions=arrayOf(MYFM_UPLOAD_PERMISSION,OWN_DATA_PERMISSION)
        requestedPermissionsFlags=intArrayOf(PackageInfo.REQUESTED_PERMISSION_GRANTED,PackageInfo.REQUESTED_PERMISSION_GRANTED)
        signatures=signs;signingInfo=SigningInfo().also{shadowOf(it).setSignatures(signs)}
    }
    private fun install(updated:Long=2000,signs:Array<Signature> = arrayOf(cert),configure:ServiceInfo.()->Unit={}){
        val pkg=info(MYFM_UPLOAD_PACKAGE,uid,updated,signs)
        val service=ServiceInfo().apply{
            packageName=MYFM_UPLOAD_PACKAGE;name=Wire.component.className;applicationInfo=pkg.applicationInfo
            exported=true;enabled=true;permission=MYFM_UPLOAD_PERMISSION;configure()
        }
        pkg.services=arrayOf(service)
        shadowOf(app.packageManager).installPackage(pkg)
        shadowOf(app.packageManager).setPackagesForUid(uid,MYFM_UPLOAD_PACKAGE)
        shadowOf(app.packageManager).addOrUpdateService(service)
    }
    @Before fun start(){
        // Explicit canonical provider identity, independent of the non-production
        // layout fixture's applicationIdSuffix. The production pin is unchanged.
        assertEquals("com.smallthingz.centeral",app.packageName)
        shadowOf(app.packageManager).installPackage(info("com.smallthingz.centeral",Process.myUid(),2000,arrayOf(cert)))
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(true)
        install()
        assertNotNull("Actual modeled installation must satisfy production account-owner admission",
            verifiedMyFmFolderInstallation(app,MYFM_UPLOAD_PACKAGE,uid))
        fake=Messenger(Handler(Looper.getMainLooper()){message->commands+=Wire.command(message);true})
        shadowOf(app).setComponentNameAndServiceForBindServiceForIntent(Wire.intent(),Wire.component,fake.binder)
        shadowOf(app).setBindServiceCallsOnServiceConnectedDirectly(true)
        binding=MyFmDemandBinding(app,Handler(Looper.getMainLooper()))
    }
    @After fun end(){binding.close();idle();ShadowBinder.reset()}
    private fun idle(){shadowOf(Looper.getMainLooper()).idle()}
    private fun startDemand(){
        binding.start(demand,15_000,{ownerLive},{results+=it});idle()
        assertEquals(1,commands.size);assertTrue(commands.single().start);assertEquals(demand,commands.single().demand)
    }
    private fun reply(value:Wire.Receipt,uid:Int=this.uid){
        ShadowBinder.setCallingUid(uid)
        try{commands.first().reply.send(Wire.result(value.demand,value.state,value.reason))}
        finally{ShadowBinder.reset()}
        idle()
    }
    @Test fun exactComponentPermissionAndInstallation(){
        val first=requireNotNull(verifiedMyFmDemandEndpoint(app))
        assertEquals(Wire.component,first.component)
        install{ exported=false };assertNull(verifiedMyFmDemandEndpoint(app))
        install{ permission="foreign.permission" };assertNull(verifiedMyFmDemandEndpoint(app))
        install(signs=arrayOf(Signature(byteArrayOf(1,2,3))))
        assertNull(verifiedMyFmDemandEndpoint(app))
        install(updated=3000)
        assertNotEquals(first,verifiedMyFmDemandEndpoint(app))
    }
    @Test fun actualBindWrongSenderAndOldTokenCannotAcknowledge(){
        startDemand()
        val prior=shadowOf(app).unboundServiceConnections.size
        reply(Wire.Receipt(demand,Wire.State.Claimed,null),uid+1)
        reply(Wire.Receipt(demand.copy(token="e".repeat(32)),Wire.State.Claimed,null))
        assertTrue(results.isEmpty())
        reply(Wire.Receipt(demand,Wire.State.NoGrants,"No folders are shared on this device"))
        assertEquals(Wire.State.NoGrants,results.single().state)
        assertEquals(prior+1,shadowOf(app).unboundServiceConnections.size)
    }
    @Test fun exactStopIgnoresLateClaimAndAcceptsOriginalRetirementOnly(){
        startDemand()
        binding.stop(demand.copy(token="e".repeat(32)),5_000);idle()
        assertEquals(1,commands.size)
        binding.stop(demand,5_000);idle()
        assertEquals(2,commands.size);assertFalse(commands.last().start)
        ownerLive=false // actual original demand may already have retired natively
        reply(Wire.Receipt(demand,Wire.State.Claimed,null))
        assertTrue(results.isEmpty())
        reply(Wire.Receipt(demand,Wire.State.Retired,null))
        assertEquals(Wire.State.Retired,results.single().state)
    }
    @Test fun originalBinderDeathCannotRetireSuccessor(){
        startDemand()
        val binder=shadowOf(fake.binder as android.os.Binder)
        val original=binder.deathRecipients.single()
        // Model the framework death callback on its actual registered
        // recipient; not a physical Android process death or native host.
        original.binderDied();idle()
        assertEquals(Wire.State.Unknown,results.single().state)
        assertFalse(binder.deathRecipients.contains(original))
        val successor=demand.copy(token="f".repeat(32))
        binding.start(successor,15_000,{ownerLive},{results+=it});idle()
        assertEquals(successor,commands.last().demand)
        original.binderDied();idle()
        assertEquals(1,results.size)
        ShadowBinder.setCallingUid(uid)
        try{commands.last().reply.send(Wire.result(successor,Wire.State.NoGrants,"No folders are shared on this device"))}
        finally{ShadowBinder.reset()}
        idle()
        assertEquals(successor,results.last().demand)
        assertEquals(Wire.State.NoGrants,results.last().state)
    }
    @Test fun replacementPackageAckNeverBecomesNativeClaim(){
        startDemand()
        install(updated=4000)
        reply(Wire.Receipt(demand,Wire.State.Claimed,null))
        assertEquals(Wire.State.Unknown,results.single().state)
        assertTrue(results.single().reason!!.contains("changed"))
    }
}
