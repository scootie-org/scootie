use super::*;
use p256::ecdsa::signature::hazmat::PrehashSigner;
use p256::ecdsa::SigningKey;
use p256::pkcs8::EncodePublicKey;
use rand::rngs::OsRng;

/// A fixed valid P-256 SPKI: the non-deterministic parts of the protocol
/// tests use freshly generated keys, this one pins the fingerprint vector.
const VALID_DER_HEX: &str = "3059301306072a8648ce3d020106082a8648ce3d0301070342000467a0991ccbcfa8b02924c58b54e902778a86990e6d67ccdbfc27f5093f23452caeeedc9725d086a4fe74f2b5706f2864ef5557e295ad50639d9e89fb5ad80818";
const VALID_FINGERPRINT: &str = "040BEFFFB941B881468E103602434859";

fn hex_bytes(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0);
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn valid_der() -> Vec<u8> {
    hex_bytes(VALID_DER_HEX)
}

#[test]
fn fingerprint_is_uppercase_hex_of_first_16_sha256_bytes() {
    assert_eq!(phone_fingerprint(&valid_der()), VALID_FINGERPRINT);
    assert_eq!(phone_fingerprint(&valid_der()).len(), 32);
}

#[test]
fn accepts_valid_p256_spki() {
    assert!(validate_phone_key(&valid_der()).is_ok());
}

#[test]
fn rejects_wrong_length() {
    let der = valid_der();
    assert!(validate_phone_key(&der[..90]).is_err());
    assert!(validate_phone_key(&[]).is_err());
    let mut long = der.clone();
    long.push(0);
    assert!(validate_phone_key(&long).is_err());
}

#[test]
fn rejects_non_p256_curve() {
    // Same 91-byte SPKI shape, different curve OID (last OID byte).
    let mut der = valid_der();
    der[22] = 0x02;
    assert!(validate_phone_key(&der).is_err());
}

#[test]
fn rejects_malformed_der_of_the_right_length() {
    let mut der = valid_der();
    der[1] = 0x58; // inner SEQUENCE length no longer matches
    assert!(validate_phone_key(&der).is_err());
}

#[test]
fn empty_value_is_healthy() {
    let store = PhoneStore::from_raw("");
    assert!(store.health().is_ok());
    assert!(store.list().is_empty());
}

#[test]
fn invalid_line_disables_the_whole_store() {
    for bad in ["not-a-key", "abc", "é", &"00".repeat(91)] {
        let mut store = PhoneStore::from_raw(&format!("{VALID_DER_HEX}\n{bad}"));
        assert!(store.health().is_err());
        assert!(!store.has(&valid_der()));
        assert!(store.list().is_empty());
        assert!(store.add(&valid_der()).is_err());
        assert!(store.remove(VALID_FINGERPRINT).is_err());
        assert!(store.clear().is_err());
    }
}

#[test]
fn public_key_value_round_trip_and_mutation() {
    let mut store = PhoneStore::from_raw(&format!("# migrated phones\n\n {VALID_DER_HEX} \n"));
    assert!(store.health().is_ok());
    store.add(&valid_der()).unwrap();
    assert_eq!(store.list(), [VALID_FINGERPRINT]);
    assert_eq!(store.raw(), format!("{}\n", VALID_DER_HEX.to_uppercase()));
    let mut reloaded = PhoneStore::from_raw(&store.raw());
    assert!(reloaded.has(&valid_der()));
    assert!(reloaded.remove(&VALID_FINGERPRINT.to_lowercase()).unwrap());
    assert!(reloaded.raw().is_empty());
    reloaded.add(&valid_der()).unwrap();
    reloaded.clear().unwrap();
    assert!(PhoneStore::from_raw(&reloaded.raw()).list().is_empty());
}

#[test]
fn unavailable_store_fails_closed() {
    let mut store = PhoneStore::unavailable("broker unavailable");
    assert!(store.health().is_err());
    assert!(store.add(&valid_der()).is_err());
    assert!(store.clear().is_err());
}

#[test]
fn invalid_key_is_rejected_without_mutation() {
    let mut store = PhoneStore::in_memory();
    assert!(store.add(&[0u8; 91]).is_err());
    assert!(store.list().is_empty());
}

fn fixture() -> (SigningKey, Vec<u8>) {
    let signing = SigningKey::random(&mut OsRng);
    let der = signing
        .verifying_key()
        .to_public_key_der()
        .unwrap()
        .as_bytes()
        .to_vec();
    assert_eq!(der.len(), 91);
    (signing, der)
}

fn signed_response(signing: &SigningKey, der: &[u8], challenge: &[u8]) -> Vec<u8> {
    let digest = phone_digest(challenge);
    let signature: Signature = signing.sign_prehash(&digest).unwrap();
    let mut resp = vec![0x01];
    resp.extend_from_slice(der);
    resp.extend_from_slice(signature.to_der().as_bytes());
    resp.extend_from_slice(&[0x90, 0x00]);
    resp
}

#[test]
fn accepts_a_valid_signature() {
    let (signing, der) = fixture();
    let challenge = [7u8; 32];
    let resp = signed_response(&signing, &der, &challenge);
    assert_eq!(
        verify_phone_response(&resp, &challenge).unwrap(),
        der.as_slice()
    );
}

#[test]
fn rejects_a_tampered_signature() {
    let (signing, der) = fixture();
    let challenge = [7u8; 32];
    let mut resp = signed_response(&signing, &der, &challenge);
    // Flip a byte inside the DER signature (after the SPKI).
    let sig_byte = 1 + 91 + 2;
    resp[sig_byte] ^= 0x01;
    assert!(verify_phone_response(&resp, &challenge).is_err());
}

#[test]
fn rejects_a_wrong_challenge() {
    let (signing, der) = fixture();
    let signed = [7u8; 32];
    let resp = signed_response(&signing, &der, &signed);
    assert!(verify_phone_response(&resp, &[8u8; 32]).is_err());
}

#[test]
fn rejects_bad_status_bytes() {
    let (signing, der) = fixture();
    let challenge = [7u8; 32];
    let mut resp = signed_response(&signing, &der, &challenge);
    let last = resp.len() - 1;
    resp[last] = 0x01;
    assert!(verify_phone_response(&resp, &challenge).is_err());

    let mut resp = signed_response(&signing, &der, &challenge);
    let status = resp.len() - 2;
    resp[status] = 0x6A;
    assert!(verify_phone_response(&resp, &challenge).is_err());
}

#[test]
fn rejects_bad_lengths_and_version() {
    let (signing, der) = fixture();
    let challenge = [7u8; 32];
    let resp = signed_response(&signing, &der, &challenge);

    assert!(verify_phone_response(&resp[..101], &challenge).is_err());
    let mut long = resp.clone();
    long.extend_from_slice(&[0u8; 80]);
    assert!(verify_phone_response(&long, &challenge).is_err());

    let mut wrong_version = resp.clone();
    wrong_version[0] = 0x02;
    assert!(verify_phone_response(&wrong_version, &challenge).is_err());

    assert!(verify_phone_response(&resp, &[0u8; 31]).is_err());
}

#[test]
fn rejects_invalid_embedded_key_and_signature_der() {
    let (signing, der) = fixture();
    let challenge = [7u8; 32];

    let mut wrong_curve = der.clone();
    wrong_curve[22] = 0x02;
    let resp = signed_response(&signing, &wrong_curve, &challenge);
    assert!(verify_phone_response(&resp, &challenge).is_err());

    let mut resp = vec![0x01];
    resp.extend_from_slice(&der);
    resp.extend_from_slice(&[0x30, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    resp.extend_from_slice(&[0x90, 0x00]);
    assert!(verify_phone_response(&resp, &challenge).is_err());
}

#[test]
fn digest_is_domain_separated() {
    let challenge = [0xA5u8; 32];
    let mut expected_input = PHONE_DOMAIN.to_vec();
    expected_input.extend_from_slice(&challenge);
    let expected: [u8; 32] = Sha256::digest(&expected_input).into();
    assert_eq!(phone_digest(&challenge), expected);

    let bare: [u8; 32] = Sha256::digest(challenge).into();
    assert_ne!(phone_digest(&challenge), bare);
    let without_nul =
        Sha256::digest([b"scootie-phone-unlock-v1".as_slice(), &challenge].concat());
    assert_ne!(phone_digest(&challenge)[..], without_nul[..]);
}

#[test]
fn random_challenge_is_32_fresh_bytes() {
    let a = random_challenge().unwrap();
    let b = random_challenge().unwrap();
    assert_eq!(a.len(), 32);
    assert_ne!(a, b);
}
