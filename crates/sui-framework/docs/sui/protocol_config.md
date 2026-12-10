---
title: Module `sui::protocol_config`
---

This module provides access to protocol configuration feature flags.
Feature flags control the availability of various protocol features and
are enabled/disabled at specific protocol versions during epoch changes.


-  [Function `is_feature_enabled`](#sui_protocol_config_is_feature_enabled)
    -  [Arguments](#@Arguments_0)
    -  [Returns](#@Returns_1)
    -  [Example (for framework use only)](#@Example_(for_framework_use_only)_2)
-  [Function `zklogin_guardian_policy`](#sui_protocol_config_zklogin_guardian_policy)


<pre><code><b>use</b> <a href="../std/ascii.md#std_ascii">std::ascii</a>;
<b>use</b> <a href="../std/bcs.md#std_bcs">std::bcs</a>;
<b>use</b> <a href="../std/option.md#std_option">std::option</a>;
<b>use</b> <a href="../std/string.md#std_string">std::string</a>;
<b>use</b> <a href="../std/vector.md#std_vector">std::vector</a>;
<b>use</b> <a href="../sui/address.md#sui_address">sui::address</a>;
<b>use</b> <a href="../sui/clock.md#sui_clock">sui::clock</a>;
<b>use</b> <a href="../sui/hex.md#sui_hex">sui::hex</a>;
<b>use</b> <a href="../sui/nitro_attestation.md#sui_nitro_attestation">sui::nitro_attestation</a>;
<b>use</b> <a href="../sui/object.md#sui_object">sui::object</a>;
<b>use</b> <a href="../sui/party.md#sui_party">sui::party</a>;
<b>use</b> <a href="../sui/transfer.md#sui_transfer">sui::transfer</a>;
<b>use</b> <a href="../sui/tx_context.md#sui_tx_context">sui::tx_context</a>;
<b>use</b> <a href="../sui/vec_map.md#sui_vec_map">sui::vec_map</a>;
</code></pre>



<a name="sui_protocol_config_is_feature_enabled"></a>

## Function `is_feature_enabled`

Checks if a specific protocol feature flag is enabled.

Restricted to internal use within the sui-framework package only.
If we need to use it in sui-system, we can add friend declarations.
We should never need to expose this to user packages.


<a name="@Arguments_0"></a>

### Arguments

* <code>feature_flag_name</code> - The name of the feature flag as bytes (e.g., b"enable_vdf")
  - It is expected to be a valid UTF-8 string
  - The flag should exist in the protocol config


<a name="@Returns_1"></a>

### Returns

* <code><b>true</b></code> if the feature is enabled in the current protocol version
* <code><b>false</b></code> if the feature is disabled


<a name="@Example_(for_framework_use_only)_2"></a>

### Example (for framework use only)

```move
use sui::protocol_config;

if (protocol_config::is_feature_enabled(b"enable_accumulators")) {
    // Accumulators are available
};
```


<pre><code><b>public</b>(<a href="../sui/package.md#sui_package">package</a>) <b>fun</b> <a href="../sui/protocol_config.md#sui_protocol_config_is_feature_enabled">is_feature_enabled</a>(feature_flag_name: vector&lt;u8&gt;): bool
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b>(<a href="../sui/package.md#sui_package">package</a>) <b>native</b> <b>fun</b> <a href="../sui/protocol_config.md#sui_protocol_config_is_feature_enabled">is_feature_enabled</a>(feature_flag_name: vector&lt;u8&gt;): bool;
</code></pre>



</details>

<a name="sui_protocol_config_zklogin_guardian_policy"></a>

## Function `zklogin_guardian_policy`

Returns whether the sender is a guardian operator and the network's approved PCRs.


<pre><code><b>public</b>(<a href="../sui/package.md#sui_package">package</a>) <b>fun</b> <a href="../sui/protocol_config.md#sui_protocol_config_zklogin_guardian_policy">zklogin_guardian_policy</a>(sender: <b>address</b>): (bool, vector&lt;<a href="../sui/nitro_attestation.md#sui_nitro_attestation_PCREntry">sui::nitro_attestation::PCREntry</a>&gt;)
</code></pre>



<details>
<summary>Implementation</summary>


<pre><code><b>public</b>(<a href="../sui/package.md#sui_package">package</a>) <b>native</b> <b>fun</b> <a href="../sui/protocol_config.md#sui_protocol_config_zklogin_guardian_policy">zklogin_guardian_policy</a>(sender: <b>address</b>): (bool, vector&lt;PCREntry&gt;);
</code></pre>



</details>
