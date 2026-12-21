// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;

use crate::error::SuiErrorKind;
use crate::nitro_attestation::NitroAttestationVerifyError;

use super::{AttestationDocument, CoseSign1};
use super::{parse_nitro_attestation, verify_nitro_attestation};
use ciborium::value::Value;
use fastcrypto::encoding::Encoding;
use fastcrypto::encoding::Hex;

const FIXED_VALID_ATTESTATION: &str =
    include_str!("nitro_attestation_no_public_key.hex").trim_ascii();
const VALID_PCR16_ATTESTATION: &str = include_str!("nitro_attestation_pcr16.hex").trim_ascii();
#[test]
fn attestation_parse_and_verify() {
    let parsed = parse_nitro_attestation(
        &Hex::decode(FIXED_VALID_ATTESTATION).unwrap(),
        true,
        true,
        true,
        true,
    )
    .unwrap();

    let res = verify_nitro_attestation(&parsed.0, &parsed.1, &parsed.2, 1731627987382);
    assert!(res.is_ok());

    // cabundle missing one
    let mut mutated_document = parsed.2.clone();
    mutated_document.cabundle.pop();
    let res = verify_nitro_attestation(&parsed.0, &parsed.1, &mutated_document, 1731627987382);
    assert_eq!(
        res.unwrap_err(),
        SuiErrorKind::NitroAttestationFailedToVerify(
            "InvalidCertificate: certificate chain issuer mismatch".to_string()
        )
    );

    // corrupted cert
    let mut mutated_document = parsed.2.clone();
    mutated_document.cabundle[parsed.2.cabundle.len() - 1][20] = 0;
    let res = verify_nitro_attestation(&parsed.0, &parsed.1, &mutated_document, 1731627987382);
    assert_eq!(
        res.unwrap_err(),
        SuiErrorKind::NitroAttestationFailedToVerify(
            "InvalidCertificate: certificate fails to verify".to_string()
        )
    );

    // corrupted cert
    let mut mutated_document = parsed.2.clone();
    mutated_document.cabundle[0][20] = 0;
    let res = verify_nitro_attestation(&parsed.0, &parsed.1, &mutated_document, 1731627987382);
    assert_eq!(
        res.unwrap_err(),
        SuiErrorKind::NitroAttestationFailedToVerify(
            "InvalidCertificate: certificate fails to verify".to_string()
        )
    );
}

#[test]
fn test_over_certificate_expiration() {
    let now = 1731627987382 + 10 * 60 * 1000; // add 10 minute, still valid
    let parsed = parse_nitro_attestation(
        &Hex::decode(FIXED_VALID_ATTESTATION).unwrap(),
        true,
        true,
        true,
        true,
    )
    .unwrap();
    let res = verify_nitro_attestation(&parsed.0, &parsed.1, &parsed.2, now);
    assert!(res.is_ok());

    let now = 1731627987382 - 10 * 60 * 1000; // substract 10 minute, still valid
    let parsed = parse_nitro_attestation(
        &Hex::decode(FIXED_VALID_ATTESTATION).unwrap(),
        true,
        true,
        true,
        true,
    )
    .unwrap();
    let res = verify_nitro_attestation(&parsed.0, &parsed.1, &parsed.2, now);
    assert!(res.is_ok());

    let now = 1731627987382 + 3 * 60 * 60 * 1000; // add 3 hours, cert expired
    let parsed = parse_nitro_attestation(
        &Hex::decode(FIXED_VALID_ATTESTATION).unwrap(),
        true,
        true,
        true,
        true,
    )
    .unwrap();
    let res = verify_nitro_attestation(&parsed.0, &parsed.1, &parsed.2, now);
    assert_eq!(
        res.unwrap_err(),
        SuiErrorKind::NitroAttestationFailedToVerify(
            "InvalidCertificate: Certificate timestamp not valid".to_string()
        )
    );

    let now = 1731627987382 - 3 * 60 * 60 * 1000; // subtract 3 hours, cert is not valid yet
    let parsed = parse_nitro_attestation(
        &Hex::decode(FIXED_VALID_ATTESTATION).unwrap(),
        true,
        true,
        true,
        true,
    )
    .unwrap();
    let res = verify_nitro_attestation(&parsed.0, &parsed.1, &parsed.2, now);
    assert_eq!(
        res.unwrap_err(),
        SuiErrorKind::NitroAttestationFailedToVerify(
            "InvalidCertificate: Certificate timestamp not valid".to_string()
        )
    );
}

#[test]
fn test_with_malformed_attestation() {
    let err = parse_nitro_attestation(&Hex::decode("0000").unwrap(), true, true, true, true)
        .unwrap_err()
        .into_inner();

    assert!(matches!(
        err,
        SuiErrorKind::NitroAttestationFailedToVerify(msg) if msg.starts_with("InvalidCoseSign1")
    ));
}

#[test]
fn test_attestation_fields_validity() {
    let mut map = BTreeMap::new();
    let res = AttestationDocument::validate_document_map(&map, true, true, true);
    assert_eq!(
        res.unwrap_err(),
        NitroAttestationVerifyError::InvalidAttestationDoc("module id not found".to_string())
    );

    // empty module id
    map.insert("module_id".to_string(), Value::Text("".to_string()));
    let res = AttestationDocument::validate_document_map(&map, true, true, true);
    assert_eq!(
        res.unwrap_err(),
        NitroAttestationVerifyError::InvalidAttestationDoc("invalid module id".to_string())
    );
    map.insert("module_id".to_string(), Value::Text("some".to_string()));

    // invalid digest
    map.insert("digest".to_string(), Value::Text("".to_string()));
    let res = AttestationDocument::validate_document_map(&map, true, true, true);
    assert_eq!(
        res.unwrap_err(),
        NitroAttestationVerifyError::InvalidAttestationDoc("invalid digest".to_string())
    );
    map.insert("digest".to_string(), Value::Text("SHA384".to_string()));

    // cert too long, 1025
    map.insert("certificate".to_string(), Value::Bytes(vec![1; 1025]));
    let res = AttestationDocument::validate_document_map(&map, true, true, true);
    assert_eq!(
        res.unwrap_err(),
        NitroAttestationVerifyError::InvalidAttestationDoc("invalid certificate".to_string())
    );
    map.insert("certificate".to_string(), Value::Bytes(vec![1]));

    map.insert(
        "timestamp".to_string(),
        Value::Integer(ciborium::value::Integer::try_from(1731627987382_i128).unwrap()),
    );

    // invalid pcr length
    map.insert(
        "pcrs".to_string(),
        Value::Map(vec![(
            Value::Integer(ciborium::value::Integer::try_from(0_i128).unwrap()),
            Value::Bytes(vec![1; 33]),
        )]),
    );
    let res = AttestationDocument::validate_document_map(&map, true, true, true);
    assert_eq!(
        res.unwrap_err(),
        NitroAttestationVerifyError::InvalidAttestationDoc("invalid PCR value length".to_string())
    );
    map.insert(
        "pcrs".to_string(),
        Value::Map(vec![(
            Value::Integer(ciborium::value::Integer::try_from(0_i128).unwrap()),
            Value::Bytes(vec![1; 32]),
        )]),
    );

    // empty cabundle
    map.insert("cabundle".to_string(), Value::Array(vec![]));
    let res = AttestationDocument::validate_document_map(&map, true, true, true);
    assert_eq!(
        res.unwrap_err(),
        NitroAttestationVerifyError::InvalidAttestationDoc("invalid ca chain length".to_string())
    );
    map.insert(
        "cabundle".to_string(),
        Value::Array(vec![Value::Bytes(vec![1])]),
    );

    // user data too long
    map.insert("user_data".to_string(), Value::Bytes(vec![1; 513]));
    let res = AttestationDocument::validate_document_map(&map, true, true, true);
    assert_eq!(
        res.unwrap_err(),
        NitroAttestationVerifyError::InvalidAttestationDoc("invalid user data".to_string())
    );
    map.insert("user_data".to_string(), Value::Bytes(vec![1; 512]));

    // public key too long
    map.insert("public_key".to_string(), Value::Bytes(vec![1; 1025]));
    let res = AttestationDocument::validate_document_map(&map, true, true, true);
    assert_eq!(
        res.unwrap_err(),
        NitroAttestationVerifyError::InvalidAttestationDoc("invalid public key".to_string())
    );
    map.insert("public_key".to_string(), Value::Bytes(vec![1; 1024]));

    let res = AttestationDocument::validate_document_map(&map, true, true, true);
    assert!(res.is_ok());
}

#[test]
fn bad_signature_cose() {
    let parsed = parse_nitro_attestation(
        &Hex::decode(FIXED_VALID_ATTESTATION).unwrap(),
        true,
        true,
        true,
        true,
    )
    .unwrap();
    let mut bad_sig = parsed.1.clone();
    bad_sig[0] ^= 0x00;
    let res = verify_nitro_attestation(&bad_sig, &parsed.1, &parsed.2, 1731627987382);
    assert_eq!(
        res.unwrap_err(),
        SuiErrorKind::NitroAttestationFailedToVerify("InvalidSignature".to_string())
    );
}

#[test]
fn invalid_cose() {
    use crate::nitro_attestation::NitroAttestationVerifyError::InvalidCoseSign1;

    let valid = vec![
        0x84, // array(4)
        0x44, 0xA1, 0x01, 0x38, 0x22, // protected: {1: -35}
        0xA0, // unprotected: {}
        // payload:
        0x58, 0x75, 0x49, 0x74, 0x20, 0x69, 0x73, 0x20, 0x61, 0x20, 0x74, 0x72, 0x75, 0x74, 0x68,
        0x20, 0x75, 0x6E, 0x69, 0x76, 0x65, 0x72, 0x73, 0x61, 0x6C, 0x6C, 0x79, 0x20, 0x61, 0x63,
        0x6B, 0x6E, 0x6F, 0x77, 0x6C, 0x65, 0x64, 0x67, 0x65, 0x64, 0x2C, 0x20, 0x74, 0x68, 0x61,
        0x74, 0x20, 0x61, 0x20, 0x73, 0x69, 0x6E, 0x67, 0x6C, 0x65, 0x20, 0x6D, 0x61, 0x6E, 0x20,
        0x69, 0x6E, 0x20, 0x70, 0x6F, 0x73, 0x73, 0x65, 0x73, 0x73, 0x69, 0x6F, 0x6E, 0x20, 0x6F,
        0x66, 0x20, 0x61, 0x20, 0x67, 0x6F, 0x6F, 0x64, 0x20, 0x66, 0x6F, 0x72, 0x74, 0x75, 0x6E,
        0x65, 0x2C, 0x20, 0x6D, 0x75, 0x73, 0x74, 0x20, 0x62, 0x65, 0x20, 0x69, 0x6E, 0x20, 0x77,
        0x61, 0x6E, 0x74, 0x20, 0x6F, 0x66, 0x20, 0x61, 0x20, 0x77, 0x69, 0x66, 0x65,
        0x2E, /* signature - length 48 x 2 */
        0x58, 0x60, /* R: */
        0xCD, 0x42, 0xD2, 0x76, 0x32, 0xD5, 0x41, 0x4E, 0x4B, 0x54, 0x5C, 0x95, 0xFD, 0xE6, 0xE3,
        0x50, 0x5B, 0x93, 0x58, 0x0F, 0x4B, 0x77, 0x31, 0xD1, 0x4A, 0x86, 0x52, 0x31, 0x75, 0x26,
        0x6C, 0xDE, 0xB2, 0x4A, 0xFF, 0x2D, 0xE3, 0x36, 0x4E, 0x9C, 0xEE, 0xE9, 0xF9, 0xF7, 0x95,
        0xA0, 0x15, 0x15, /* S: */
        0x5B, 0xC7, 0x12, 0xAA, 0x28, 0x63, 0xE2, 0xAA, 0xF6, 0x07, 0x8A, 0x81, 0x90, 0x93, 0xFD,
        0xFC, 0x70, 0x59, 0xA3, 0xF1, 0x46, 0x7F, 0x64, 0xEC, 0x7E, 0x22, 0x1F, 0xD1, 0x63, 0xD8,
        0x0B, 0x3B, 0x55, 0x26, 0x25, 0xCF, 0x37, 0x9D, 0x1C, 0xBB, 0x9E, 0x51, 0x38, 0xCC, 0xD0,
        0x7A, 0x19, 0x31,
    ];
    // Empty unprotected header and correct protected header are both accepted.
    assert!(CoseSign1::parse_and_validate(&valid, false).is_ok());
    assert!(CoseSign1::parse_and_validate(&valid, true).is_ok());

    let Value::Array(fields) = ciborium::de::from_reader(valid.as_slice()).unwrap() else {
        panic!("expected COSE_Sign1 array");
    };
    let encode = |fields| {
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&Value::Array(fields), &mut bytes).unwrap();
        bytes
    };

    // Reject the wrong protected-header algorithm: -7 instead of -35.
    let mut modified = fields.clone();
    modified[0] = Value::Bytes(vec![0xa1, 0x01, 0x26]);
    let bytes = encode(modified);
    assert!(CoseSign1::parse_and_validate(&bytes, false).is_err());
    assert!(CoseSign1::parse_and_validate(&bytes, true).is_err());

    // Reject a protected header with the wrong key: {2: -35}.
    let mut modified = fields.clone();
    modified[0] = Value::Bytes(vec![0xa1, 0x02, 0x38, 0x22]);
    let bytes = encode(modified);
    assert!(CoseSign1::parse_and_validate(&bytes, false).is_err());
    assert!(CoseSign1::parse_and_validate(&bytes, true).is_err());

    // Exact-shape validation rejects protected duplicates without the legacy duplicate scan.
    let mut modified = fields.clone();
    modified[0] = Value::Bytes(vec![0xa2, 0x01, 0x38, 0x22, 0x01, 0x38, 0x22]);
    let bytes = encode(modified);
    assert!(matches!(
        CoseSign1::parse_and_validate(&bytes, false).unwrap_err(),
        InvalidCoseSign1(message) if message.contains("duplicate key found in CBOR map")
    ));
    assert_eq!(
        CoseSign1::parse_and_validate(&bytes, true).unwrap_err(),
        InvalidCoseSign1("invalid cbor header".to_string()),
    );

    // Reject extra entries in the protected header.
    let mut modified = fields.clone();
    modified[0] = Value::Bytes(vec![0xa2, 0x01, 0x38, 0x22, 0x02, 0x00]);
    let bytes = encode(modified);
    assert!(CoseSign1::parse_and_validate(&bytes, false).is_err());
    assert!(CoseSign1::parse_and_validate(&bytes, true).is_err());

    // Only the legacy path accepts a nonempty unprotected map.
    let mut modified = fields.clone();
    modified[1] = Value::Map(vec![(
        Value::Integer(4.into()),
        Value::Bytes(vec![0x31, 0x31]),
    )]);
    let bytes = encode(modified);
    assert!(CoseSign1::parse_and_validate(&bytes, false).is_ok());
    assert!(CoseSign1::parse_and_validate(&bytes, true).is_err());

    // Both paths reject duplicate keys in the unprotected header.
    let mut modified = fields.clone();
    modified[1] = Value::Map(vec![
        (
            Value::Integer(4.into()),
            Value::Bytes(vec![0x31, 0x31])
        );
        2
    ]);
    let bytes = encode(modified);
    assert!(CoseSign1::parse_and_validate(&bytes, false).is_err());
    assert!(CoseSign1::parse_and_validate(&bytes, true).is_err());

    // Reject a null protected header.
    let mut modified = fields.clone();
    modified[0] = Value::Null;
    let bytes = encode(modified);
    assert!(CoseSign1::parse_and_validate(&bytes, false).is_err());
    assert!(CoseSign1::parse_and_validate(&bytes, true).is_err());

    // Reject a null unprotected header.
    let mut modified = fields.clone();
    modified[1] = Value::Null;
    let bytes = encode(modified);
    assert!(CoseSign1::parse_and_validate(&bytes, false).is_err());
    assert!(CoseSign1::parse_and_validate(&bytes, true).is_err());

    // Reject an array instead of an unprotected map.
    let mut modified = fields.clone();
    modified[1] = Value::Array(vec![]);
    let bytes = encode(modified);
    assert!(CoseSign1::parse_and_validate(&bytes, false).is_err());
    assert!(CoseSign1::parse_and_validate(&bytes, true).is_err());

    // Reject a null payload.
    let mut modified = fields.clone();
    modified[2] = Value::Null;
    let bytes = encode(modified);
    assert!(CoseSign1::parse_and_validate(&bytes, false).is_err());
    assert!(CoseSign1::parse_and_validate(&bytes, true).is_err());

    // Reject an empty payload.
    let mut modified = fields.clone();
    modified[2] = Value::Bytes(vec![]);
    let bytes = encode(modified);
    assert!(CoseSign1::parse_and_validate(&bytes, false).is_err());
    assert!(CoseSign1::parse_and_validate(&bytes, true).is_err());

    // Reject a payload at the exclusive size limit.
    let mut modified = fields.clone();
    modified[2] = Value::Bytes(vec![0; 16384]);
    let bytes = encode(modified);
    assert!(CoseSign1::parse_and_validate(&bytes, false).is_err());
    assert!(CoseSign1::parse_and_validate(&bytes, true).is_err());

    // Reject a null signature.
    let mut modified = fields.clone();
    modified[3] = Value::Null;
    let bytes = encode(modified);
    assert!(CoseSign1::parse_and_validate(&bytes, false).is_err());
    assert!(CoseSign1::parse_and_validate(&bytes, true).is_err());

    // Reject a signature with the wrong length: 64 instead of 96 bytes.
    let mut modified = fields.clone();
    modified[3] = Value::Bytes(vec![0; 64]);
    let bytes = encode(modified);
    assert!(CoseSign1::parse_and_validate(&bytes, false).is_err());
    assert!(CoseSign1::parse_and_validate(&bytes, true).is_err());

    // Reject a missing signature field.
    let mut modified = fields.clone();
    modified.pop();
    let bytes = encode(modified);
    assert!(CoseSign1::parse_and_validate(&bytes, false).is_err());
    assert!(CoseSign1::parse_and_validate(&bytes, true).is_err());

    // Only the legacy path accepts an extra array field.
    let mut modified = fields.clone();
    modified.push(Value::Null);
    let bytes = encode(modified);
    assert!(CoseSign1::parse_and_validate(&bytes, false).is_ok());
    assert!(CoseSign1::parse_and_validate(&bytes, true).is_err());

    // Tag 18 is accepted; tag 19 is rejected.
    let mut tagged = vec![0xd2];
    tagged.extend_from_slice(&valid);
    assert!(CoseSign1::parse_and_validate(&tagged, false).is_ok());
    assert!(CoseSign1::parse_and_validate(&tagged, true).is_ok());
    tagged[0] = 0xd3;
    assert_eq!(
        CoseSign1::parse_and_validate(&tagged, false).unwrap_err(),
        InvalidCoseSign1("invalid tag".to_string()),
    );
    assert_eq!(
        CoseSign1::parse_and_validate(&tagged, true).unwrap_err(),
        InvalidCoseSign1("invalid tag".to_string()),
    );
}

#[test]
fn reject_non_strict_cbor_encodings() {
    let valid = Hex::decode(FIXED_VALID_ATTESTATION).unwrap();
    let Value::Array(fields) = ciborium::de::from_reader(valid.as_slice()).unwrap() else {
        panic!("expected COSE_Sign1 array");
    };
    let encode = |value: &Value| {
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(value, &mut bytes).unwrap();
        bytes
    };
    let check = |bytes: &[u8], message: &str| {
        // Protocol versions before the flag retain their original acceptance behavior.
        assert!(parse_nitro_attestation(bytes, true, true, true, false).is_ok());
        let err = parse_nitro_attestation(bytes, true, true, true, true).unwrap_err();
        assert!(err.to_string().contains(message), "{err}");
    };

    // Neither a second CBOR item nor an incomplete suffix may follow the document.
    for suffix in [&[0x00][..], &[0xff][..], &[0x58][..]] {
        let mut bytes = valid.clone();
        bytes.extend_from_slice(suffix);
        check(&bytes, "trailing bytes");
        let mut tagged = vec![0xd2];
        tagged.extend_from_slice(&bytes);
        check(&tagged, "trailing bytes");
    }

    for index in [0, 2, 3] {
        let Value::Bytes(contents) = &fields[index] else {
            panic!("expected byte string");
        };
        // Use two chunks so rejection cannot depend on an empty segment.
        let mut bytes = vec![0x84];
        for (i, field) in fields.iter().enumerate() {
            if i == index {
                bytes.push(0x5f);
                let mid = contents.len() / 2;
                bytes.extend(encode(&Value::Bytes(contents[..mid].to_vec())));
                bytes.extend(encode(&Value::Bytes(contents[mid..].to_vec())));
                bytes.push(0xff);
            } else {
                bytes.extend(encode(field));
            }
        }
        check(&bytes, "indefinite-length byte strings");
        let mut tagged = vec![0xd2];
        tagged.extend_from_slice(&bytes);
        check(&tagged, "indefinite-length byte strings");
    }

    // Encapsulated CBOR must also consume the complete protected header and payload.
    for index in [0, 2] {
        let mut modified = fields.clone();
        let Value::Bytes(contents) = &mut modified[index] else {
            panic!("expected byte string");
        };
        contents.push(0x00);
        let message = if index == 0 {
            "invalid cbor header"
        } else {
            "trailing bytes"
        };
        check(&encode(&Value::Array(modified)), message);
    }

    // Byte strings nested in the payload (for example PCRs and certificates) also
    // need to preserve their original definite-length encoding.
    let Value::Bytes(payload) = &fields[2] else {
        panic!("expected payload bytes");
    };
    let Value::Map(entries) = ciborium::de::from_reader(payload.as_slice()).unwrap() else {
        panic!("expected payload map");
    };
    let mut payload = vec![0xa0 | entries.len() as u8];
    for (key, value) in entries {
        payload.extend(encode(&key));
        if key == Value::Text("certificate".to_string()) {
            payload.push(0x5f);
            payload.extend(encode(&value));
            payload.push(0xff);
        } else {
            payload.extend(encode(&value));
        }
    }
    let mut modified = fields.clone();
    modified[2] = Value::Bytes(payload);
    check(
        &encode(&Value::Array(modified)),
        "indefinite-length byte strings",
    );

    // An indefinite-length array remains valid: only byte strings are restricted.
    let mut bytes = vec![0x9f];
    bytes.extend_from_slice(&valid[1..]);
    bytes.push(0xff);
    assert!(parse_nitro_attestation(&bytes, true, true, true, true).is_ok());
}

#[test]
fn verify_attestation_with_simplified_header_validation() {
    let (mut signature, message, payload) = parse_nitro_attestation(
        &Hex::decode(FIXED_VALID_ATTESTATION).unwrap(),
        true,
        true,
        true,
        true,
    )
    .unwrap();
    assert!(verify_nitro_attestation(&signature, &message, &payload, 1731627987382).is_ok());
    signature[0] ^= 1;
    assert!(verify_nitro_attestation(&signature, &message, &payload, 1731627987382).is_err());
}

#[test]
fn attestation_parse_all_pcrs() {
    // parse with include_all_nonzero_pcrs=true, pcr16 should be present, in addition to 0, 1, 2, 4.
    // But all zero required PCRs are missing: 3 and 8.
    let parsed_all_pcrs = parse_nitro_attestation(
        &Hex::decode(VALID_PCR16_ATTESTATION).unwrap(),
        true,
        true,
        false,
        true,
    )
    .unwrap();
    assert_eq!(
        parsed_all_pcrs
            .2
            .pcr_map
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        vec![0, 1, 2, 4, 16]
    );
    assert_eq!(*parsed_all_pcrs.2.pcr_map.get(&16).unwrap(), Hex::decode("28827566f8b004a75ccd77ffab1813059cfc384b3b23f926728263fecb03e97d4928fbef613791fcb233d7b16ad74b94").unwrap());
    let res = verify_nitro_attestation(
        &parsed_all_pcrs.0,
        &parsed_all_pcrs.1,
        &parsed_all_pcrs.2,
        1762795380000,
    );
    assert!(res.is_ok());

    // parse with always_include_required_pcrs=true, all 0, 1, 2, 3, 4, 8 are present AND pcr16
    // is included since its nonzero.
    let parsed_with_zeroed = parse_nitro_attestation(
        &Hex::decode(VALID_PCR16_ATTESTATION).unwrap(),
        true,
        true,
        true,
        true,
    )
    .unwrap();
    assert_eq!(
        parsed_with_zeroed
            .2
            .pcr_map
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        vec![0, 1, 2, 3, 4, 8, 16]
    );

    // parse with legacy flag false, pcr16 should be missing. All 0, 1, 2, 3, 4, 8 are present.
    let parsed = parse_nitro_attestation(
        &Hex::decode(VALID_PCR16_ATTESTATION).unwrap(),
        true,
        false,
        false,
        true,
    )
    .unwrap();
    assert_eq!(
        parsed.2.pcr_map.keys().cloned().collect::<Vec<_>>(),
        vec![0, 1, 2, 3, 4, 8]
    );
}
