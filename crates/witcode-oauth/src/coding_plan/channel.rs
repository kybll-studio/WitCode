//! `coding-plan-subscription` ServiceChannel adapter (33 methods, no events).

use std::sync::Arc;

use serde_json::{Map, Value as Json};
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};

use crate::coding_plan::service::CodingPlanSubscriptionService;
use crate::error::ServiceResult;
use crate::wire::{
    args_from_value, event_not_found, json_to_value, method_not_found, optional_object_arg,
    required_object_arg,
};

pub const CODING_PLAN_SUBSCRIPTION_CHANNEL_NAME: &str =
    witcode_shared::channels::service_channels::CODING_PLAN_SUBSCRIPTION;

pub const CODING_PLAN_SUBSCRIPTION_METHODS: [&str; 33] = [
    "batchPreview",
    "bindStripeCard",
    "calculateEnterpriseOrder",
    "cancelEnterpriseOrder",
    "checkEnterpriseOrderStatus",
    "checkPayment",
    "checkPaypalSupport",
    "checkPendingOrders",
    "claimManualPlan",
    "continueEnterpriseOrderPayment",
    "createEnterpriseOrder",
    "createPaypalSetupToken",
    "createSign",
    "getBillingDiscount",
    "getDynamicWorkflowClientConfig",
    "getEnterpriseBalance",
    "getEnterprisePendingOrders",
    "getEnterprisePricing",
    "getForceUpdateConfig",
    "getManualClaimPlanPreviews",
    "getModelContextBudgetStrategy",
    "getOffPeakClientConfig",
    "getRequestVerificationConfig",
    "getStartPlanPreview",
    "getStaticProducts",
    "getStaticTeamProducts",
    "payStripe",
    "preview",
    "productInfo",
    "queryStripeCards",
    "subscribePaypal",
    "unbindStripeCard",
    "updateSign",
];

pub struct CodingPlanSubscriptionChannel {
    service: Arc<CodingPlanSubscriptionService>,
}

impl CodingPlanSubscriptionChannel {
    pub fn new(service: impl Into<Arc<CodingPlanSubscriptionService>>) -> Self {
        Self {
            service: service.into(),
        }
    }

    pub fn service(&self) -> &Arc<CodingPlanSubscriptionService> {
        &self.service
    }
}

fn wire_error(error: Error) -> crate::error::ServiceError {
    crate::error::ServiceError::new(error.to_string())
}

async fn dispatch(
    service: &CodingPlanSubscriptionService,
    command: &str,
    arg: &Value,
) -> ServiceResult<Value> {
    let args = args_from_value(arg);
    let required_object = |index: usize, name: &str| -> ServiceResult<Map<String, Json>> {
        required_object_arg(&args, index, name).map_err(wire_error)
    };
    let optional_object = |index: usize, name: &str| -> ServiceResult<Map<String, Json>> {
        optional_object_arg(&args, index, name).map_err(wire_error)
    };
    let result: Json = match command {
        "batchPreview" => {
            let request = optional_object(0, "request")?;
            service.batch_preview(&Json::Object(request)).await?
        }
        "bindStripeCard" => {
            let request = required_object(0, "request")?;
            service.bind_stripe_card(&Json::Object(request)).await?
        }
        "calculateEnterpriseOrder" => {
            let request = required_object(0, "request")?;
            service
                .calculate_enterprise_order(&Json::Object(request))
                .await?
        }
        "cancelEnterpriseOrder" => {
            let request = required_object(0, "request")?;
            service
                .cancel_enterprise_order(&Json::Object(request))
                .await?
        }
        "checkEnterpriseOrderStatus" => {
            let request = required_object(0, "request")?;
            service
                .check_enterprise_order_status(&Json::Object(request))
                .await?
        }
        "checkPayment" => {
            let request = required_object(0, "request")?;
            service.check_payment(&Json::Object(request)).await?
        }
        "checkPaypalSupport" => {
            let request = optional_object(0, "request")?;
            service.check_paypal_support(&Json::Object(request)).await?
        }
        "checkPendingOrders" => {
            let request = optional_object(0, "request")?;
            service.check_pending_orders(&Json::Object(request)).await?
        }
        "claimManualPlan" => {
            let request = required_object(0, "request")?;
            service.claim_manual_plan(&Json::Object(request)).await?
        }
        "continueEnterpriseOrderPayment" => {
            let request = required_object(0, "request")?;
            service
                .continue_enterprise_order_payment(&Json::Object(request))
                .await?
        }
        "createEnterpriseOrder" => {
            let request = required_object(0, "request")?;
            service
                .create_enterprise_order(&Json::Object(request))
                .await?
        }
        "createPaypalSetupToken" => {
            let request = required_object(0, "request")?;
            service
                .create_paypal_setup_token(&Json::Object(request))
                .await?
        }
        "createSign" => {
            let request = required_object(0, "request")?;
            service.create_sign(&Json::Object(request)).await?
        }
        "getBillingDiscount" => match service.get_billing_discount().await? {
            Some(value) => value,
            None => return Ok(Value::Undefined),
        },
        "getDynamicWorkflowClientConfig" => {
            let request = optional_object(0, "options")?;
            service
                .get_dynamic_workflow_client_config(Some(&Json::Object(request)))
                .await?
        }
        "getEnterpriseBalance" => service.get_enterprise_balance().await?,
        "getEnterprisePendingOrders" => service.get_enterprise_pending_orders().await?,
        "getEnterprisePricing" => {
            let request = optional_object(0, "request")?;
            service
                .get_enterprise_pricing(&Json::Object(request))
                .await?
        }
        "getForceUpdateConfig" => service.get_force_update_config().await?,
        "getManualClaimPlanPreviews" => service.get_manual_claim_plan_previews().await?,
        "getModelContextBudgetStrategy" => service.get_model_context_budget_strategy().await?,
        "getOffPeakClientConfig" => {
            let request = optional_object(0, "options")?;
            service
                .get_off_peak_client_config(Some(&Json::Object(request)))
                .await?
        }
        "getRequestVerificationConfig" => service.get_request_verification_config().await?,
        "getStartPlanPreview" => service.get_start_plan_preview().await?,
        "getStaticProducts" => service.get_static_products().await?,
        "getStaticTeamProducts" => service.get_static_team_products().await?,
        "payStripe" => {
            let request = required_object(0, "request")?;
            service.pay_stripe(&Json::Object(request)).await?
        }
        "preview" => {
            let request = required_object(0, "request")?;
            service.preview(&Json::Object(request)).await?
        }
        "productInfo" => {
            let request = required_object(0, "request")?;
            service.product_info(&Json::Object(request)).await?
        }
        "queryStripeCards" => {
            let request = optional_object(0, "request")?;
            service.query_stripe_cards(&Json::Object(request)).await?
        }
        "subscribePaypal" => {
            let request = required_object(0, "request")?;
            service.subscribe_paypal(&Json::Object(request)).await?
        }
        "unbindStripeCard" => {
            let request = required_object(0, "request")?;
            service.unbind_stripe_card(&Json::Object(request)).await?
        }
        "updateSign" => {
            let request = required_object(0, "request")?;
            service.update_sign(&Json::Object(request)).await?
        }
        _ => return Ok(Value::Undefined),
    };
    Ok(json_to_value(result))
}

impl<C: Send + Sync + 'static> ServerChannel<C> for CodingPlanSubscriptionChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        let command_owned = command.to_owned();
        Box::pin(async move {
            if !CODING_PLAN_SUBSCRIPTION_METHODS.contains(&command_owned.as_str()) {
                return Err(method_not_found(&command_owned));
            }
            dispatch(&self.service, &command_owned, &arg)
                .await
                .map_err(Into::into)
        })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        _listener: EventListener,
    ) -> Result<Subscription, Error> {
        Err(event_not_found(event))
    }
}

pub fn register_coding_plan_subscription_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: impl Into<Arc<CodingPlanSubscriptionService>>,
) {
    server.register_channel(
        CODING_PLAN_SUBSCRIPTION_CHANNEL_NAME,
        Arc::new(CodingPlanSubscriptionChannel::new(service)),
    );
}
