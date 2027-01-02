import type { Held } from './useChatRuntime'

/** What happens next to a held conversation, after the line saying why. */
export function heldEnding(held: Held): string {
  if (!held.resumable) return ' \u2014 send a message to pick it up again once this is sorted.'
  if (held.approval) return ' \u2014 it will carry on as soon as somebody answers.'
  if (held.cappedOnly) return ' \u2014 it will automatically continue once more tokens are available.'
  return ' \u2014 it will carry on by itself once this is sorted.'
}
