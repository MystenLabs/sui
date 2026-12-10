async fn trigger_sui_mint(message: &CctpMessageSent, context: &mut BridgeContext) -> Result<(), BridgeError> {
    // Create mint transaction
    let transaction = create_mint_transaction(message).await?;

    // Add additional logging for debugging
    sui_logger::info!(
        "Triggering Sui mint for message: {}",
        message.message_id
    );

    // Execute transaction on Sui
    context.execute_transaction(transaction).await
}