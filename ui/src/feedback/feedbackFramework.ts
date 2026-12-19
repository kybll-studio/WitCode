import {
  DEFAULT_FEEDBACK_TICKET_FRAMEWORK,
  type WitCodeProvider,
  type FeedbackTicketFramework,
} from "@witcode/shared";

export function inferFeedbackFrameworkFromAgentProvider(
  _provider: WitCodeProvider | null | undefined,
): FeedbackTicketFramework {
  return DEFAULT_FEEDBACK_TICKET_FRAMEWORK;
}
