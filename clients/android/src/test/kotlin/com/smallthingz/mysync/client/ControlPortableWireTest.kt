// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import java.io.*
import org.junit.Assert.*
import org.junit.Test

class ControlPortableWireTest {
    private val id = Identity("a".repeat(64), "b".repeat(64), "c".repeat(64))
    private val remote = "d".repeat(64)
    private val key = "writer/${id.local}/index"
    private fun input(bytes: ByteArray) = DataInputStream(ByteArrayInputStream(bytes))
    private fun bytes(block: DataOutputStream.() -> Unit): ByteArray = ByteArrayOutputStream().also { DataOutputStream(it).use(block) }.toByteArray()
    private fun identity(actual: Identity = id) = "ORE2${actual.account}${actual.local}${actual.epoch}".toByteArray(Charsets.US_ASCII)
    private fun receipt(): ByteArray = bytes { writeByte(2); writeInt(130); writeShort(2); write(id.local.toByteArray()); write(remote.toByteArray()) }

    @Test fun exactOriginalEpochAndRosterWithoutEofOnRetainedOpen() {
        val stream=input(identity()+receipt()+byteArrayOf(3))
        val out=ByteArrayOutputStream()
        assertEquals(Result.Ok(listOf(id.local,remote)),startControl(stream,DataOutputStream(out),id){true})
        assertArrayEquals(byteArrayOf(5)+id.account.toByteArray()+id.epoch.toByteArray(),out.toByteArray())
        assertEquals(3,stream.read()) // next retained response untouched
    }
    @Test fun staleAccountEpochAndPreCancellationNeverEmitConfirmation() {
        for ((actual,expected) in listOf(id.copy(account="f".repeat(64)) to Result.AccountChanged,
            id.copy(local="f".repeat(64)) to Result.AccountChanged,id.copy(epoch="f".repeat(64)) to Result.OwnerChanged,
            id to Result.Cancelled)) {
            val out=ByteArrayOutputStream()
            assertEquals(expected,startControl(input(identity(actual)),DataOutputStream(out),id){false})
            assertEquals(0,out.size())
        }
    }
    @Test fun readEmptyAbsentWriteAndCloseAreExactDistinctFrames() {
        val stream=input(byteArrayOf(2,0,0,0,0,3,1,1));val out=ByteArrayOutputStream();val dest=DataOutputStream(out)
        val empty=exchangeControl(stream,dest,ControlOp.READ,key,null){true} as Result.Ok
        assertEquals(0,empty.value.size)
        assertEquals(Result.Absent,exchangeControl(stream,dest,ControlOp.READ,key,null){true})
        val chunk=ByteArray(CONTROL_CHUNK_BYTES){(it * 17).toByte()}
        assertTrue(exchangeControl(stream,dest,ControlOp.WRITE,key,chunk){true} is Result.Ok)
        assertTrue(exchangeControl(stream,dest,ControlOp.CLOSE,null,null){true} is Result.Ok)
        val expected=bytes {
            repeat(2){writeInt(1+4+key.length);writeByte(1);writeInt(key.length);write(key.toByteArray())}
            writeInt(1+4+key.length+4+chunk.size);writeByte(2);writeInt(key.length);write(key.toByteArray());writeInt(chunk.size);write(chunk)
            writeInt(1);writeByte(3)
        }
        assertArrayEquals(expected,out.toByteArray())
    }
    @Test fun invalidKeyAndChunkCannotEmitBytesAndCloseRequiresEof() {
        val out=ByteArrayOutputStream();val dest=DataOutputStream(out)
        for (bad in listOf("writer/${id.local}/blob/${"f".repeat(64)}/00","writer/${id.local}/blob/${"f".repeat(64)}/4294967296", "writer/${id.local}/index/extra")) {
            assertThrows(IllegalArgumentException::class.java){exchangeControl(input(byteArrayOf()),dest,ControlOp.READ,bad,null){true}}
        }
        assertThrows(IllegalArgumentException::class.java){exchangeControl(input(byteArrayOf()),dest,ControlOp.WRITE,key,ByteArray(CONTROL_CHUNK_BYTES+1)){true}}
        assertEquals(0,out.size())
        assertThrows(IOException::class.java){exchangeControl(input(byteArrayOf(1,1)),dest,ControlOp.CLOSE,null,null){true}}
        assertThrows(IOException::class.java){exchangeControl(input(byteArrayOf(2,0,0,0,0)),dest,ControlOp.WRITE,key,byteArrayOf()){true}}
    }
    @Test fun headWaitNoFieldsExactReceiptsAndPreCancel() {
        for ((byte,event) in listOf(1 to ControlHeadEvent.INITIAL, 2 to ControlHeadEvent.CHANGED, 3 to ControlHeadEvent.RECONCILE_TIMEOUT)) {
            val out=ByteArrayOutputStream()
            val receipt=exchangeControl(input(byteArrayOf(2,0,0,0,1,byte.toByte())),DataOutputStream(out),ControlOp.WAIT_HEADS,null,null){true} as Result.Ok
            assertEquals(event,ControlHeadEvent.decode(receipt.value))
            assertArrayEquals(byteArrayOf(0,0,0,1,4),out.toByteArray())
        }
        for (bad in listOf(byteArrayOf(1),byteArrayOf(3),byteArrayOf(2,0,0,0,2,1,2),byteArrayOf(2,0,0,0,1,4))) {
            assertThrows(IOException::class.java){exchangeControl(input(bad),DataOutputStream(ByteArrayOutputStream()),ControlOp.WAIT_HEADS,null,null){true}}
        }
        val cancelled=ByteArrayOutputStream()
        assertEquals(Result.Cancelled,exchangeControl(input(byteArrayOf()),DataOutputStream(cancelled),ControlOp.WAIT_HEADS,null,null){false})
        assertEquals(0,cancelled.size())
        assertThrows(IllegalArgumentException::class.java){exchangeControl(input(byteArrayOf()),DataOutputStream(cancelled),ControlOp.WAIT_HEADS,key,null){true}}
        assertEquals(0,cancelled.size())
    }
    @Test fun commonTypedConfirmationUsesExactEpochAndRefusesUnassignedModes() {
        for(mode in listOf(2,4,5,8,9,10,11)){
            val out=ByteArrayOutputStream()
            assertEquals(Result.Ok(Unit),confirmResourceMode(input(identity()),DataOutputStream(out),id,mode){true})
            assertArrayEquals(byteArrayOf(mode.toByte())+id.account.toByteArray()+id.epoch.toByteArray(),out.toByteArray())
        }
        for(mode in listOf(0,1,3,6,7,255)){
            val out=ByteArrayOutputStream()
            assertThrows(IllegalArgumentException::class.java){confirmResourceMode(input(identity()),DataOutputStream(out),id,mode){true}}
            assertEquals(0,out.size())
        }
    }

}
