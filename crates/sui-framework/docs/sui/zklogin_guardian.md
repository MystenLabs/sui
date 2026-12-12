---
title: Module `sui::zklogin_guardian`
---

Registry of enclave signing keys authorized to act as zkLogin guardians.


-  [Struct `ZkLoginGuardianState`](#sui_zklogin_guardian_ZkLoginGuardianState)
-  [Struct `GuardianStateKey`](#sui_zklogin_guardian_GuardianStateKey)
-  [Constants](#@Constants_0)
-  [Function `create`](#sui_zklogin_guardian_create)
-  [Function `register`](#sui_zklogin_guardian_register)
-  [Function `remove`](#sui_zklogin_guardian_remove)
-  [Function `matches_pcrs`](#sui_zklogin_guardian_matches_pcrs)


<pre><code><b>use</b> <a href="../std/ascii.md#std_ascii">std::ascii</a>;
<b>use</b> <a href="../std/bcs.md#std_bcs">std::bcs</a>;
<b>use</b> <a href="../std/option.md#std_option">std::option</a>;
<b>use</b> <a href="../std/string.md#std_string">std::string</a>;
<b>use</b> <a href="../std/vector.md#std_vector">std::vector</a>;
<b>use</b> <a href="../sui/address.md#sui_address">sui::address</a>;
<b>use</b> <a href="../sui/clock.md#sui_clock">sui::clock</a>;
<b>use</b> <a href="../sui/derived_object.md#sui_derived_object">sui::derived_object</a>;
<b>use</b> <a href="../sui/dynamic_field.md#sui_dynamic_field">sui::dynamic_field</a>;
<b>use</b> <a href="../sui/hex.md#sui_hex">sui::hex</a>;
<b>use</b> <a href="../sui/nitro_attestation.md#sui_nitro_attestation">sui::nitro_attestation</a>;
<b>use</b> <a href="../sui/object.md#sui_object">sui::object</a>;
<b>use</b> <a href="../sui/party.md#sui_party">sui::party</a>;
<b>use</b> <a href="../sui/protocol_config.md#sui_protocol_config">sui::protocol_config</a>;
<b>use</b> <a href="../sui/transfer.md#sui_transfer">sui::transfer</a>;
<b>use</b> <a href="../sui/tx_context.md#sui_tx_context">sui::tx_context</a>;
<b>use</b> <a href="../sui/vec_map.md#sui_vec_map">sui::vec_map</a>;
</code></pre>



<a name="sui_zklogin_guardian_ZkLoginGuardianState"></a>

## Struct `ZkLoginGuardianState`



<pre><code><b>public</b> <b>struct</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_ZkLoginGuardianState">ZkLoginGuardianState</a> <b>has</b> key
</code></pre>



<details>
<summary>Fields</summary>


<dl>
<dt>
<code>id: <a href="../sui/object.md#sui_object_UID">sui::object::UID</a></code>
</dt>
<dd>
</dd>
<dt>
<code>active_enclave_ephemeral_pks: vector&lt;vector&lt;u8&gt;&gt;</code>
</dt>
<dd>
</dd>
</dl>


</details>

<a name="sui_zklogin_guardian_GuardianStateKey"></a>

## Struct `GuardianStateKey`



<pre><code><b>public</b> <b>struct</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_GuardianStateKey">GuardianStateKey</a> <b>has</b> <b>copy</b>, drop, store
</code></pre>



<details>
<summary>Fields</summary>


<dl>
</dl>


</details>

<a name="@Constants_0"></a>

## Constants


<a name="sui_zklogin_guardian_ENotOperator"></a>



<pre><code><b>const</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_ENotOperator">ENotOperator</a>: u64 = 0;
</code></pre>



<a name="sui_zklogin_guardian_EUnexpectedPcrs"></a>



<pre><code><b>const</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_EUnexpectedPcrs">EUnexpectedPcrs</a>: u64 = 1;
</code></pre>



<a name="sui_zklogin_guardian_EUnexpectedPublicKey"></a>



<pre><code><b>const</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_EUnexpectedPublicKey">EUnexpectedPublicKey</a>: u64 = 2;
</code></pre>



<a name="sui_zklogin_guardian_EKeyAlreadyRegistered"></a>



<pre><code><b>const</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_EKeyAlreadyRegistered">EKeyAlreadyRegistered</a>: u64 = 3;
</code></pre>



<a name="sui_zklogin_guardian_EKeyNotRegistered"></a>



<pre><code><b>const</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_EKeyNotRegistered">EKeyNotRegistered</a>: u64 = 4;
</code></pre>



<a name="sui_zklogin_guardian_EInvalidParent"></a>



<pre><code><b>const</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_EInvalidParent">EInvalidParent</a>: u64 = 5;
</code></pre>



<a name="sui_zklogin_guardian_create"></a>

## Function `create`

Creates the shared registry by claiming its ID under the Sui system state UID.


<pre><code><b>public</b> <b>fun</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_create">create</a>(system_state_id: &<b>mut</b> <a href="../sui/object.md#sui_object_UID">sui::object::UID</a>)
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b> <b>fun</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_create">create</a>(system_state_id: &<b>mut</b> UID) {
    <b>assert</b>!(system_state_id.to_address() == @0x5, <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_EInvalidParent">EInvalidParent</a>);
    <a href="../sui/transfer.md#sui_transfer_share_object">transfer::share_object</a>(<a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_ZkLoginGuardianState">ZkLoginGuardianState</a> {
        id: <a href="../sui/derived_object.md#sui_derived_object_claim">derived_object::claim</a>(system_state_id, <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_GuardianStateKey">GuardianStateKey</a>()),
        active_enclave_ephemeral_pks: vector[],
    });
}
</code></pre>



</details>

<a name="sui_zklogin_guardian_register"></a>

## Function `register`

Registers the ephemeral public key from a verified Nitro attestation.
The operator authorizes the key and its attestation by signing the enclosing transaction.


<pre><code><b>entry</b> <b>fun</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_register">register</a>(state: &<b>mut</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_ZkLoginGuardianState">sui::zklogin_guardian::ZkLoginGuardianState</a>, attestation: vector&lt;u8&gt;, <a href="../sui/clock.md#sui_clock">clock</a>: &<a href="../sui/clock.md#sui_clock_Clock">sui::clock::Clock</a>, ctx: &<a href="../sui/tx_context.md#sui_tx_context_TxContext">sui::tx_context::TxContext</a>)
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>entry</b> <b>fun</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_register">register</a>(
    state: &<b>mut</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_ZkLoginGuardianState">ZkLoginGuardianState</a>,
    attestation: vector&lt;u8&gt;,
    <a href="../sui/clock.md#sui_clock">clock</a>: &Clock,
    ctx: &TxContext,
) {
    <b>let</b> (is_operator, approved_pcrs) = <a href="../sui/protocol_config.md#sui_protocol_config_zklogin_guardian_policy">protocol_config::zklogin_guardian_policy</a>(ctx.sender());
    <b>assert</b>!(is_operator, <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_ENotOperator">ENotOperator</a>);
    <b>let</b> document = <a href="../sui/nitro_attestation.md#sui_nitro_attestation_load_verified">nitro_attestation::load_verified</a>(attestation, <a href="../sui/clock.md#sui_clock">clock</a>);
    <b>assert</b>!(<a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_matches_pcrs">matches_pcrs</a>(document.pcrs(), &approved_pcrs), <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_EUnexpectedPcrs">EUnexpectedPcrs</a>);
    <b>let</b> attested = document.public_key();
    <b>assert</b>!(attested.is_some(), <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_EUnexpectedPublicKey">EUnexpectedPublicKey</a>);
    <b>let</b> ephemeral_public_key = *attested.<a href="../sui/borrow.md#sui_borrow">borrow</a>();
    <b>assert</b>!(!ephemeral_public_key.is_empty(), <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_EUnexpectedPublicKey">EUnexpectedPublicKey</a>);
    <b>let</b> keys = &<b>mut</b> state.active_enclave_ephemeral_pks;
    <b>assert</b>!(!keys.contains(&ephemeral_public_key), <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_EKeyAlreadyRegistered">EKeyAlreadyRegistered</a>);
    keys.push_back(ephemeral_public_key);
}
</code></pre>



</details>

<a name="sui_zklogin_guardian_remove"></a>

## Function `remove`

Any allowlisted operator can revoke an active enclave signing key.


<pre><code><b>entry</b> <b>fun</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_remove">remove</a>(state: &<b>mut</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_ZkLoginGuardianState">sui::zklogin_guardian::ZkLoginGuardianState</a>, ephemeral_public_key: vector&lt;u8&gt;, ctx: &<a href="../sui/tx_context.md#sui_tx_context_TxContext">sui::tx_context::TxContext</a>)
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>entry</b> <b>fun</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_remove">remove</a>(
    state: &<b>mut</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_ZkLoginGuardianState">ZkLoginGuardianState</a>,
    ephemeral_public_key: vector&lt;u8&gt;,
    ctx: &TxContext,
) {
    <b>let</b> (is_operator, _) = <a href="../sui/protocol_config.md#sui_protocol_config_zklogin_guardian_policy">protocol_config::zklogin_guardian_policy</a>(ctx.sender());
    <b>assert</b>!(is_operator, <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_ENotOperator">ENotOperator</a>);
    <b>let</b> keys = &<b>mut</b> state.active_enclave_ephemeral_pks;
    <b>let</b> (found, index) = keys.index_of(&ephemeral_public_key);
    <b>assert</b>!(found, <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_EKeyNotRegistered">EKeyNotRegistered</a>);
    keys.<a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_remove">remove</a>(index);
}
</code></pre>



</details>

<a name="sui_zklogin_guardian_matches_pcrs"></a>

## Function `matches_pcrs`



<pre><code><b>fun</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_matches_pcrs">matches_pcrs</a>(pcrs: &vector&lt;<a href="../sui/nitro_attestation.md#sui_nitro_attestation_PCREntry">sui::nitro_attestation::PCREntry</a>&gt;, expected: &vector&lt;<a href="../sui/nitro_attestation.md#sui_nitro_attestation_PCREntry">sui::nitro_attestation::PCREntry</a>&gt;): bool
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>fun</b> <a href="../sui/zklogin_guardian.md#sui_zklogin_guardian_matches_pcrs">matches_pcrs</a>(
    pcrs: &vector&lt;<a href="../sui/nitro_attestation.md#sui_nitro_attestation_PCREntry">nitro_attestation::PCREntry</a>&gt;,
    expected: &vector&lt;<a href="../sui/nitro_attestation.md#sui_nitro_attestation_PCREntry">nitro_attestation::PCREntry</a>&gt;,
): bool {
    !expected.is_empty() && expected.all!(|<b>entry</b>| {
        pcrs.any!(|pcr| pcr.index() == <b>entry</b>.index() && pcr.value() == <b>entry</b>.value())
    })
}
</code></pre>



</details>
