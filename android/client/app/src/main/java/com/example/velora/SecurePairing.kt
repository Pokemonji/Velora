package com.example.velora

import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import java.io.IOException
import java.io.InputStream
import java.net.Inet4Address
import java.net.InetAddress
import java.net.Socket
import java.security.KeyStore
import java.security.MessageDigest
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.Mac
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

// Encryption is supplied by WireGuard in Tailscale, not this HMAC handshake.
// Pairing authenticates the application before it authorizes any session.
internal object SecurePairing {
    private const val ALIAS="velora_v5_pairing"
    private val random=SecureRandom()
    private val magic="RSP5".toByteArray(Charsets.US_ASCII)
    fun tailnet(a:InetAddress):Boolean {
        val b=a.address
        return a is Inet4Address && b[0].toInt() and 255==100 && (b[1].toInt() and 255) in 64..127
    }
    fun parseHost(value:String):InetAddress? {
        val parts=value.trim().split('.').map{it.toIntOrNull()}
        if(parts.size!=4||parts.any{it==null||it !in 0..255})return null
        return InetAddress.getByAddress(ByteArray(4){parts[it]!!.toByte()}).takeIf{tailnet(it)}
    }
    // Use the VPN's own local IPv4 address, never listen on wildcard/LAN.
    // Android may have more than one VPN network record during transitions.
    fun localAddress(context:Context,host:InetAddress):InetAddress {
        require(tailnet(host)){"Use the Windows Tailscale IPv4 address."}
        val cm=context.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
        val addresses=cm.allNetworks.flatMap{network->
            val caps=cm.getNetworkCapabilities(network)
            if(caps?.hasTransport(NetworkCapabilities.TRANSPORT_VPN)!=true)emptyList()
            else{
                val link=cm.getLinkProperties(network)
                if(link==null||link.routes.none{it.matches(host)})emptyList()
                else link.linkAddresses.map{it.address}.filter{tailnet(it)&&it!=host}
            }
        }.distinct()
        require(addresses.size==1){"Connect Tailscale on Android and allow this app to use its VPN. No unique VPN IPv4 route found."}
        return addresses.single()
    }
    private fun prefs(context:Context)=context.getSharedPreferences("velora_pairing_v5",Context.MODE_PRIVATE)
    private fun secretKey():SecretKey {
        val ks=KeyStore.getInstance("AndroidKeyStore").apply{load(null)}
        (ks.getKey(ALIAS,null) as? SecretKey)?.let{return it}
        val g=KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES,"AndroidKeyStore")
        g.init(KeyGenParameterSpec.Builder(ALIAS,KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM).setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256).build())
        return g.generateKey()
    }
    private fun slot(host:InetAddress)="peer:"+host.hostAddress
    fun read(context:Context,host:InetAddress):ByteArray? {
        val saved=prefs(context).getString(slot(host),null)?:return null
        val data=Base64.decode(saved,Base64.NO_WRAP)
        require(data.size==44){"Invalid encrypted pairing. Forget and pair again."}
        val cipher=Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.DECRYPT_MODE,secretKey(),GCMParameterSpec(128,data.copyOfRange(0,12)))
        cipher.updateAAD(slot(host).toByteArray(Charsets.UTF_8))
        return cipher.doFinal(data.copyOfRange(12,data.size)).also{check(it.size==16)}
    }
    fun generate(context:Context,host:InetAddress):ByteArray {
        val key=ByteArray(16).also{random.nextBytes(it)}
        val cipher=Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE,secretKey())
        cipher.updateAAD(slot(host).toByteArray(Charsets.UTF_8))
        val ciphertext=cipher.doFinal(key)
        check(cipher.iv.size==12)
        check(prefs(context).edit().putString(slot(host),Base64.encodeToString(cipher.iv+ciphertext,Base64.NO_WRAP)).commit())
        return key
    }
    fun forget(context:Context,host:InetAddress){check(prefs(context).edit().remove(slot(host)).commit())}
    fun code(k:ByteArray):String=k.joinToString(""){"%02x".format(it.toInt() and 255)}
    private fun mac(key:ByteArray,role:String,a:ByteArray,b:ByteArray):ByteArray {
        val h=Mac.getInstance("HmacSHA256")
        h.init(SecretKeySpec(key,"HmacSHA256"))
        h.update(role.toByteArray(Charsets.US_ASCII));h.update(magic);h.update(a);h.update(b)
        return h.doFinal()
    }
    private fun exact(input:InputStream,n:Int,deadline:Long):ByteArray{
        val out=ByteArray(n);var pos=0
        while(pos<n){if(System.nanoTime()>deadline)throw IOException("Pairing timeout");val read=input.read(out,pos,n-pos);if(read<0)throw IOException("Pairing connection ended");pos+=read}
        return out
    }
    fun authenticateHost(sock:Socket,key:ByteArray) {
        val deadline=System.nanoTime()+2_000_000_000L
        val input=sock.getInputStream();val output=sock.getOutputStream()
        val hello=exact(input,36,deadline)
        if(!MessageDigest.isEqual(hello.copyOfRange(0,4),magic))throw IOException("Updated paired Windows host required")
        val a=hello.copyOfRange(4,36)
        val b=ByteArray(32).also{random.nextBytes(it)}
        output.write(b+mac(key,"Velora-v5/phone",a,b))
        val answer=exact(input,32,deadline)
        if(!MessageDigest.isEqual(answer,mac(key,"Velora-v5/host",a,b)))throw IOException("Pairing authentication failed")
        output.write(1)
    }
    fun selfTest(){
        val key=ByteArray(16){1};val a=ByteArray(32){2};val b=ByteArray(32){3}
        check(!MessageDigest.isEqual(mac(key,"Velora-v5/phone",a,b),mac(key,"Velora-v5/host",a,b)))
        check(tailnet(InetAddress.getByName("100.64.0.1"))&&!tailnet(InetAddress.getByName("100.128.0.1")))
    }
}
