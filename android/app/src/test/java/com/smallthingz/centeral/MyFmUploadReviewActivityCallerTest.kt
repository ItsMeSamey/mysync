package com.smallthingz.centeral

import android.app.Activity
import android.app.Application
import android.content.ComponentName
import android.content.pm.ApplicationInfo
import android.content.pm.PackageInfo
import android.content.pm.ProviderInfo
import android.content.pm.Signature
import android.content.pm.SigningInfo
import android.os.Process
import android.os.UserManager
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.io.File
import java.security.cert.CertificateFactory

/** Real pinned framework caller APIs against owned PM fixture, not a physical
 * Activity result or proof Android preserves caller facts across rotation. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk=[28,35],manifest=Config.NONE,application=Application::class,
    packageName="com.smallthingz.centeral")
class MyFmUploadReviewActivityCallerTest {
    private val app:Application get()=RuntimeEnvironment.getApplication()
    private val uid get()=(Process.myUid()/100_000)*100_000+12345
    private val signer by lazy {
        Signature(requireNotNull(javaClass.getResourceAsStream("/centeral-release-public-cert.pem")).use{
            CertificateFactory.getInstance("X.509").generateCertificate(it).encoded
        })
    }
    @Suppress("DEPRECATION")
    private fun info(id:String,packageUid:Int,permission:Boolean=true):PackageInfo=PackageInfo().apply{
        packageName=id;firstInstallTime=1000L;lastUpdateTime=2000L;versionCode=11;setLongVersionCode(11)
        applicationInfo=ApplicationInfo().apply{
            packageName=id;this.uid=packageUid;enabled=true;targetSdkVersion=35
            sourceDir=if(id==app.packageName)app.applicationInfo.sourceDir else File(app.cacheDir,"owned-meta.apk").also{
                if(!it.exists())it.writeText("owned fixture metadata")
            }.absolutePath
            publicSourceDir=sourceDir
        }
        requestedPermissions=arrayOf(MYFM_UPLOAD_PERMISSION)
        requestedPermissionsFlags=intArrayOf(if(permission)PackageInfo.REQUESTED_PERMISSION_GRANTED else 0)
        signatures=arrayOf(signer)
        signingInfo=SigningInfo().also{shadowOf(it).setSignatures(arrayOf(signer))}
    }
    @Before fun packages(){
        assertEquals("com.smallthingz.centeral",app.packageName)
        shadowOf(app.packageManager).installPackage(info(app.packageName,Process.myUid()))
        installMyFm()
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(true)
    }
    private fun installMyFm(updated:Long=2000L){
        val myfm=info(MYFM_UPLOAD_PACKAGE,uid).also{it.lastUpdateTime=updated}
        val provider=ProviderInfo().apply{
            packageName=MYFM_UPLOAD_PACKAGE;applicationInfo=myfm.applicationInfo
            name="dev.myfm.centeral.LinkedUploadProvider";authority=MYFM_UPLOAD_AUTHORITY
            exported=true;enabled=true;grantUriPermissions=false
            readPermission=MYFM_UPLOAD_PERMISSION;writePermission=MYFM_UPLOAD_PERMISSION
        }
        myfm.providers=arrayOf(provider)
        shadowOf(app.packageManager).installPackage(myfm)
        shadowOf(app.packageManager).setPackagesForUid(uid,MYFM_UPLOAD_PACKAGE)
        shadowOf(app.packageManager).addOrUpdateProvider(provider)
    }
    // Pinned ShadowActivity 4.15.1 stores one ComponentName. CallingPackage
    // is derived from it; setCallingActivity overwrites a previous package.
    // Exercise actual framework-observed foreign/missing caller
    // negatives; this shadow cannot model independent contradictory fields, never fabricate an independent getter.
    private fun caller(activity:Activity,component:ComponentName?=
        ComponentName(MYFM_UPLOAD_PACKAGE,"dev.myfm.OwnedFixtureActivity")){
        shadowOf(activity).setCallingActivity(component)
        assertEquals(component,activity.callingActivity)
        assertEquals(component?.packageName,activity.callingPackage)
    }
    @Test fun actualFrameworkCallerMustHaveBothExactPackageAndActivity(){
        val owner=Robolectric.buildActivity(Activity::class.java).setup()
        val activity=owner.get()
        assertEquals("com.smallthingz.centeral",activity.packageName)
        caller(activity)
        val original=requireNotNull(MyFmUploadReviewCaller.activity(activity))
        assertEquals(uid,original.principal.uid)
        shadowOf(activity).setCallingPackage("wrong.app")
        assertEquals("wrong.app",activity.callingPackage)
        assertEquals("wrong.app",activity.callingActivity?.packageName)
        assertNull(MyFmUploadReviewCaller.activity(activity))
        caller(activity,component=ComponentName("wrong.app","wrong.app.Entry"))
        assertNull(MyFmUploadReviewCaller.activity(activity))
        caller(activity,component=null)
        assertNull(MyFmUploadReviewCaller.activity(activity))
        owner.pause().stop().destroy()
    }
    @Test fun replacementActivityMustReobserveSignedCallerNeverInheritAssumption(){
        val original=Robolectric.buildActivity(Activity::class.java).setup()
        caller(original.get())
        val observed=requireNotNull(MyFmUploadReviewCaller.activity(original.get()))
        original.pause().stop().destroy()
        val replacement=Robolectric.buildActivity(Activity::class.java).setup()
        // Actual framework facts absent in new fixture => deny.
        assertNull(MyFmUploadReviewCaller.activity(replacement.get()))
        caller(replacement.get())
        assertEquals(observed,MyFmUploadReviewCaller.activity(replacement.get()))
        shadowOf(app.packageManager).setPackagesForUid(uid,MYFM_UPLOAD_PACKAGE,"foreign.shared")
        assertNull(MyFmUploadReviewCaller.activity(replacement.get()))
        replacement.pause().stop().destroy()
    }
    @Test fun sameSignerUidUpdateChangesExactLaunchCallerIdentity(){
        val original=Robolectric.buildActivity(Activity::class.java).setup()
        val activity=original.get()
        caller(activity)
        val retained=requireNotNull(MyFmUploadReviewCaller.activity(activity))
        installMyFm(updated=3000L)
        val replacement=requireNotNull(MyFmUploadReviewCaller.activity(activity))
        assertEquals(retained.principal,replacement.principal)
        assertEquals(retained.component,replacement.component)
        assertNotEquals(retained.installEpoch,replacement.installEpoch)
        assertNotEquals(retained,replacement) // exact launch worker/delivery equality rejects
        original.pause().stop().destroy()
    }
}
