//! Run in a separate process so other tests cannot install a global provider.
#![cfg(all(feature = "reqwest-client", feature = "ring"))]

#[tokio::test]
async fn default_client_leaves_the_process_provider_unset() {
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    let _client = salvo_proxy::ReqwestClient::default();
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
}
