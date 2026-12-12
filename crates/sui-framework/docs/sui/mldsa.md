---
title: Module `sui::mldsa`
---

This module verifies ML-DSA signatures as specified in FIPS 204
(https://nvlpubs.nist.gov/nistpubs/FIPS/NIST.FIPS.204.pdf).
It is only available on devnet and testnet.


-  [Constants](#@Constants_0)
-  [Function `mldsa65_verify`](#sui_mldsa_mldsa65_verify)


<pre><code></code></pre>



<a name="@Constants_0"></a>

## Constants


<a name="sui_mldsa_ENotSupported"></a>



<pre><code><b>const</b> <a href="../sui/mldsa.md#sui_mldsa_ENotSupported">ENotSupported</a>: u64 = 0;
</code></pre>



<a name="sui_mldsa_mldsa65_verify"></a>

## Function `mldsa65_verify`

- <code>signature</code>: The 3309-byte ML-DSA-65 signature, encoded as in FIPS 204.
- <code>public_key</code>: The 1952-byte ML-DSA-65 public key, encoded as in FIPS 204.
- <code>msg</code>: The message that we test the signature against.

If the signature is a valid ML-DSA-65 signature of the message and public key, return true.
Otherwise, return false. This is pure ML-DSA verification (FIPS 204 Algorithm 3, ML-DSA.Verify)
with an empty context string.

A Sui ML-DSA-65 account signature is serialized as
<code>0x07 || signature (3309 bytes) || public_key (1952 bytes)</code>, so split it before calling this.
It signs <code>blake2b256(intent || <a href="../sui/bcs.md#sui_bcs">bcs</a>(value))</code>, not the raw value, so pass that digest as <code>msg</code>;
for a personal message, <code>intent</code> is <code>x"030000"</code>.
The account's address is <code>blake2b256(0x07 || public_key)</code>. Check that it is the address you
expect, since anyone can make a valid signature with a key of their own.

ML-DSA signing is randomized by default, so a signer can produce many valid signatures for the
same key and message. Do not use signature bytes as an identifier or a replay key.

Aborts with <code><a href="../sui/mldsa.md#sui_mldsa_ENotSupported">ENotSupported</a></code> if ML-DSA-65 verification is not enabled on the network.


<pre><code><b>public</b> <b>fun</b> <a href="../sui/mldsa.md#sui_mldsa_mldsa65_verify">mldsa65_verify</a>(signature: &vector&lt;u8&gt;, public_key: &vector&lt;u8&gt;, msg: &vector&lt;u8&gt;): bool
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> <b>native</b> <b>fun</b> <a href="../sui/mldsa.md#sui_mldsa_mldsa65_verify">mldsa65_verify</a>(
    signature: &vector&lt;u8&gt;,
    public_key: &vector&lt;u8&gt;,
    msg: &vector&lt;u8&gt;,
): bool;
</code></pre>



</details>
