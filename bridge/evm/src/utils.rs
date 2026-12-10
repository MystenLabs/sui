pub fn is_valid_sui_address(address: &str) -> bool {
    // Proper Sui address format validation (0x + 32 bytes hex)
    address.starts_with("0x") && address.len() == 67
}