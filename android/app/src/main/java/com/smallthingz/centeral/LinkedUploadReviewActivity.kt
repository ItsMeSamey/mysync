package com.smallthingz.centeral

import android.content.Intent
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.View
import android.widget.LinearLayout
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import smallthingz.ui.text.NativeTypographyRole
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/** Held unregistered signature-only Activity. Actual framework callingActivity
 * is required (explicit launch for result), no paths/URI grants or identity
 * extras. The model survives configuration change; cold process recreation
 * never recreates the original native draft or a reviewed selection. */
class LinkedUploadReviewActivity : ComponentActivity() {
    private lateinit var ui: CenteralNativeUi
    private lateinit var model: LinkedUploadReviewModel
    private lateinit var root: LinearLayout
    private var content: View? = null
    private val attachment=Any()

    override fun onCreate(savedInstanceState:Bundle?) {
        val mode=ThemePreference.load {
            getSharedPreferences(MainActivity::class.java.simpleName,MODE_PRIVATE)
                .getString("appearance_theme",null)
        }
        when(mode) {
            ThemeMode.Light -> setTheme(R.style.Theme_Centeral_Light)
            ThemeMode.Dark -> setTheme(R.style.Theme_Centeral_Dark)
            ThemeMode.System -> Unit
        }
        super.onCreate(savedInstanceState)
        setResult(RESULT_CANCELED)
        val caller=MyFmUploadReviewCaller.activity(this)
        // No optional identity/path extras or Intent data accepted at all.
        if(caller==null || intent.data!=null || intent.clipData!=null ||
            intent.extras?.isEmpty==false || intent.flags and
            (Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION or
                Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION or Intent.FLAG_GRANT_PREFIX_URI_PERMISSION)!=0) {
            finish();return
        }
        model=ViewModelProvider(this)[LinkedUploadReviewModel::class.java]
        if(savedInstanceState!=null && !model.hasOriginal()) {
            // Lost process/model: no hidden re-review. Durable native original
            // draft is cleanup debt, never regenerated from Bundle.
            finish();return
        }
        ui=CenteralNativeUi(this,mode.resolvesDark(resources.configuration))
        root=ui.column(gapDp=0)
        setContentView(root)
        ui.bindWindow(root)
        onBackPressedDispatcher.addCallback(this,object:OnBackPressedCallback(true){
            override fun handleOnBackPressed(){ model.cancel();finish() }
        })
        if(!model.attach(attachment,applicationContext,caller,::render)){
            model.cancel();finish()
        }
    }

    private fun render(state:LinkedUploadReviewModel.State) {
        if(isFinishing || isDestroyed) return
        val current=MyFmUploadHostRuntime.currentRootReviews()
        val caller=MyFmUploadReviewCaller.activity(this)
        if(caller==null || !model.matches(current,caller)){
            model.cancel();finish();return
        }
        content?.let {root.removeView(it);ui.release(it)}
        val view=when(state){
            LinkedUploadReviewModel.State.Loading,
            LinkedUploadReviewModel.State.Preparing -> ui.column(ui.sharingProgress())
            is LinkedUploadReviewModel.State.Choose -> ui.scroll(ui.column(
                ui.text("Choose a linked device",role=NativeTypographyRole.TITLE_LARGE),
                *state.selection.targets.map { target ->
                    val name = target.facts.label
                    val duplicate = state.selection.targets.count { it.facts.label == name } > 1
                    val label = if (duplicate) name + " (" + target.facts.device.take(8) + ")" else name
                    ui.button(label,true,CenteralButtonTier.OUTLINED) { model.select(target) }
                }.toTypedArray(),
                ui.button("Cancel",true,CenteralButtonTier.TEXT){model.cancel();finish()},
            ))
            is LinkedUploadReviewModel.State.Confirm -> {
                val limits=listOf(16,32,64)
                ui.scroll(ui.column(
                    ui.text(if(state.selection.targets.count {it.facts.label==state.target.facts.label}>1)
                        state.target.facts.label + " (" + state.target.facts.device.take(8) + ")"
                        else state.target.facts.label,role=NativeTypographyRole.TITLE_LARGE),
                    // Security-essential review detail, not a state label:
                    // local directory selection is a second MyFM consent.
                    ui.text("Create new files. Existing file contents cannot be read or overwritten.",tone=CenteralTextTone.MUTED),
                    ui.text("Maximum file size"),
                    ui.row(*limits.map { mib ->
                        ui.button("$mib MiB",true,
                            if(mib==state.mib) CenteralButtonTier.FILLED else CenteralButtonTier.OUTLINED
                        ){model.limit(mib)}
                    }.toTypedArray()),
                    ui.button("Allow new files"){model.confirm()},
                    ui.button("Back",true,CenteralButtonTier.TEXT){model.backToTargets()},
                ))
            }
            is LinkedUploadReviewModel.State.Prepared -> {
                // Worker already verified exact original native receipt and
                // current owner. This final main guard is local, nonblocking.
                val result=model.takeResult(current,caller,state.original)
                if(result==null){model.cancel();finish();return}
                // Exact serialized receipt was validated on the retained
                // worker; no native/JSON proof work on the UI thread.
                setResult(RESULT_OK,Intent().putExtra("draft",result.original.attempt)
                    .putExtra("approval_request",result.approvalBytes()))
                model.markDelivered()
                finish();return
            }
            LinkedUploadReviewModel.State.Failed -> ui.column(
                ui.text("Folder review unavailable",role=NativeTypographyRole.TITLE_LARGE),
                ui.button("Close"){model.cancel();finish()},
            )
        }
        content=view
        root.addView(view,LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT,
            LinearLayout.LayoutParams.MATCH_PARENT))
    }

    override fun onDestroy() {
        if(::model.isInitialized) model.detach(attachment)
        if(::ui.isInitialized) ui.close()
        super.onDestroy()
    }
}

/** One retained local review worker only while explicit review is pending.
 * Worker tasks retain original selection/prepared result even if Activity
 * rotates or closes. Unknown native prepare retains durable original debt;
 * no retry. No root or vault path is stored in ViewModel or Bundle. */
internal class LinkedUploadReviewModel:ViewModel() {
    sealed interface State {
        data object Loading:State
        class Choose(val selection:MyFmUploadRootReviewController.Selection):State
        class Confirm(val selection:MyFmUploadRootReviewController.Selection,
            val target:MyFmUploadRootReviewController.Target,val mib:Int):State
        data object Preparing:State
        class Prepared(val original:MyFmUploadRootReviewController.Prepared,
            bytes:ByteArray):State {
            private val exactBytes=bytes.copyOf()
            fun approvalBytes()=exactBytes.copyOf()
        }
        data object Failed:State
    }
    private val main=Handler(Looper.getMainLooper())
    private val worker=Executors.newSingleThreadExecutor { task -> Thread(task,"original-folder-review") }
    private val cancelled=AtomicBoolean(false)
    private var state:State=State.Loading
    private var controller:MyFmUploadRootReviewController?=null
    private var caller:MyFmUploadEndpointIdentity?=null
    private var attachment:Any?=null
    private var render:((State)->Unit)?=null
    // Worker-only original state and flags. Cleanup runs serially after any
    // actual native request; no coroutine cancellation drops a joined result.
    private var selection:MyFmUploadRootReviewController.Selection?=null
    private var prepareCorrelation:String?=null
    private var prepared:MyFmUploadRootReviewController.Prepared?=null
    private val delivered=AtomicBoolean(false)
    private val deliveryClaimed=AtomicBoolean(false)

    private fun checkMain(){check(Looper.myLooper()==Looper.getMainLooper())}
    private var factoryEntered=false
    fun hasOriginal():Boolean{checkMain();return factoryEntered}
    fun matches(current:MyFmUploadRootReviewController?,actualCaller:MyFmUploadEndpointIdentity):Boolean{
        checkMain()
        if(cancelled.get() || actualCaller!=caller || !factoryEntered)return false
        // The retained ViewModel may rotate during its one original worker
        // factory. No controller/draft is delivered or reissued until joined.
        if(controller==null)return state==State.Loading || state==State.Failed
        return current===controller && current?.deliveryAdmissionOpen()==true
    }
    fun attach(key:Any,app:android.content.Context,actualCaller:MyFmUploadEndpointIdentity,
        callback:(State)->Unit):Boolean{
        checkMain()
        if(cancelled.get())return false
        if(!factoryEntered){
            factoryEntered=true;caller=actualCaller
            worker.execute{
                if(cancelled.get())return@execute
                try{
                    val original=MyFmUploadHostRuntime.ensureCurrentRootReviews(app,actualCaller)
                    if(cancelled.get())return@execute
                    val actual=original.targets(actualCaller)
                    selection=actual
                    if(cancelled.get()){
                        runCatching{original.cancelSelection(actual)}
                        return@execute
                    }
                    main.post{
                        if(cancelled.get()){
                            // Original worker retained unentered selection;
                            // cancellation never creates a new native draft.
                            workerCleanupSelection(original,actual)
                        }else{
                            controller=original
                            state=if(actual.targets.isEmpty())State.Failed else State.Choose(actual)
                            render?.invoke(state)
                        }
                    }
                }catch(_:Exception){post(State.Failed)}
            }
        }else if(!matches(MyFmUploadHostRuntime.currentRootReviews(),actualCaller))return false
        attachment=key;render=callback
        callback(state)
        return true
    }
    private fun workerCleanupSelection(original:MyFmUploadRootReviewController,
        selection:MyFmUploadRootReviewController.Selection){
        // Cancellation can shut down ViewModel worker before the main result
        // callback; cleanup-only exact unentered selection, no new request.
        java.util.concurrent.CompletableFuture.runAsync{runCatching{original.cancelSelection(selection)}}
    }
    fun detach(key:Any){
        checkMain()
        if(attachment===key){attachment=null;render=null}
    }
    private fun post(next:State){
        main.post{
            if(!cancelled.get()){
                state=next
                render?.invoke(next)
            }
        }
    }
    private fun set(next:State){checkMain();state=next;render?.invoke(next)}
    fun select(target:MyFmUploadRootReviewController.Target){
        checkMain()
        val choose=state as? State.Choose ?:return
        check(choose.selection.targets.any{it===target})
        set(State.Confirm(choose.selection,target,64))
    }
    fun limit(mib:Int){
        checkMain();require(mib in setOf(16,32,64))
        val current=state as? State.Confirm ?:return
        set(State.Confirm(current.selection,current.target,mib))
    }
    fun backToTargets(){
        checkMain()
        val current=state as? State.Confirm ?:return
        set(State.Choose(current.selection))
    }
    fun confirm(){
        checkMain()
        val current=state as? State.Confirm ?:return
        val original=checkNotNull(controller)
        if(cancelled.get()||!original.deliveryAdmissionOpen())return
        set(State.Preparing)
        if(cancelled.get())return
        worker.execute{
            if(cancelled.get()) return@execute
            try{
                val result=original.confirmTarget(current.selection,current.target,
                    MyFmUploadProfile(current.mib*1048576L,67108864L,8,65503)) { correlation ->
                    prepareCorrelation=correlation
                }
                prepared=result
                original.verifyPreparedDelivery(result)
                post(State.Prepared(result,MyFmUploadWire.reviewRequestBytes(result.approval)))
            }catch(_ :Exception){post(State.Failed)}
        }
    }
    fun takeResult(current:MyFmUploadRootReviewController?,actualCaller:MyFmUploadEndpointIdentity,
        expected:MyFmUploadRootReviewController.Prepared):State.Prepared?{
        checkMain()
        val original=state as? State.Prepared ?:return null
        if(!matches(current,actualCaller) || original.original!==expected ||
            !deliveryClaimed.compareAndSet(false,true)) return null
        return original
    }
    fun markDelivered(){checkMain();check(deliveryClaimed.get());delivered.set(true)}
    fun cancel(){
        checkMain()
        if(!cancelled.compareAndSet(false,true))return
        val original=controller
        val principal=caller?.principal
        if(original==null || principal==null){
            worker.shutdown();return
        }
        worker.execute{
            if(!delivered.get()){
                val correlation=prepared?.attempt ?: prepareCorrelation
                if(correlation!=null){
                    // Exact original draft even if native reply was lost; if
                    // stale cleanup remains debt, never issue a replacement.
                    runCatching { original.retireOriginal(principal,correlation) }
                }else{
                    // If confirmation failed before retaining an original
                    // attempt, only the unentered exact selection may remain.
                    selection?.let { runCatching {original.cancelSelection(it)} }
                }
            }
        }
        worker.shutdown()
    }
    override fun onCleared(){cancel();super.onCleared()}
}
