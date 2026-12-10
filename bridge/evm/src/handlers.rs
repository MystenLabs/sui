pub async fn handle_cctp_message_sent(
    message: &CctpMessageSent,
    context: &mut BridgeContext,
) -> Result<(), BridgeError> {
    // Check if the message is already processed
    if context.is_message_processed(message.message_id).await? {
        return Ok(());
    }

    // Validate the message
    if !message.is_valid() {
        return Err(BridgeError::InvalidMessage);
    }

    // Mark message as processed
    context.mark_message_as_processed(message.message_id).await?;

    // Additional validation for Sui-specific parameters
    if message.destination_chain != Chain::Sui {
        return Err(BridgeError::InvalidDestinationChain);
    }

    // Ensure recipient address is properly formatted for Sui
    if !is_valid_sui_address(&message.recipient) {
        return Err(BridgeError::InvalidRecipientAddress);
    }

    // Trigger the mint transaction on Sui
    trigger_sui_mint(message, context).await
}