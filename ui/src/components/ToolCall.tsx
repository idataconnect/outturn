import type { ToolCallMessagePartProps } from '@assistant-ui/react'
import type { ReactNode } from 'react'
import { Ban, Check, LoaderCircle, ShieldQuestion, TriangleAlert } from 'lucide-react'

import { heldRequest, type HeldAnswer } from '../lib/held'

/**
 * A tool the agent ran, shown above the reply it fed.
 *
 * The verb and nothing else. This is the fallback -- what every tool without a
 * renderer of its own gets -- and a fallback that shows a tool's output shows
 * whatever shape that output happens to have, which is JSON. An expander onto
 * raw JSON is not disclosure; it is the machinery showing through, and it
 * arrives by default on every tool anyone adds later.
 *
 * So showing more than the verb is opt-in, and opting in means writing a
 * renderer for that specific tool in `toolRenderers`. That forces the question
 * "what would a person want to see here" to be answered once per tool, by
 * someone who knows the answer, instead of being answered "the JSON" for all
 * of them by this file.
 *
 * Failures are the exception: something did not go as the verb said it would,
 * and the reader has no other way to find out what.
 */
/**
 * The sentence a failure should be read as.
 *
 * Tools report failures as `{"error": "..."}`, which is the right shape for
 * the model and the wrong one for a person: shown raw it is a line of JSON
 * with the words somewhere inside it. The message is lifted out when it is
 * there, and anything else is shown as it came.
 */
function errorMessage(details: string): string {
  try {
    const parsed: unknown = JSON.parse(details)
    if (
      typeof parsed === 'object' &&
      parsed !== null &&
      typeof (parsed as { error?: unknown }).error === 'string'
    ) {
      return (parsed as { error: string }).error
    }
  } catch {
    // Not JSON: it is already prose.
  }
  return details
}

/**
 * Four states, told apart at a glance: a spinner while the tool is running,
 * a tick once it has answered, a warning if what came back was an error, and
 * a shield if it is waiting on somebody.
 * Held is not failed, so it is never drawn as one: no red, no warning sign,
 * and none of the refusal's own words, which say "error" because they are
 * written for the model. It says it is waiting for approval and which request
 * that is; once somebody answers, it says who approved or declined it, in the
 * colors of an ordinary call.
 * The action reads in the present tense either way -- "Fetching..." -- so
 * the icon is what says whether that is happening or has happened.
 */
export default function ToolCall({
  toolName,
  args,
  children,
  failure,
}: ToolCallMessagePartProps & {
  children?: ReactNode
  /** Why a tool that ran without error still did not do what it set out to:
   *  a fetch the server answered with 401. Shown as a failure, in these words. */
  failure?: string
}) {
  const action = typeof args?.action === 'string' ? args.action : ''
  const gated = args?.gated === true && failure === undefined
  const isError = !gated && (args?.isError === true || failure !== undefined)
  const pending = args?.pending === true && !isError && !gated
  const details = typeof args?.details === 'string' ? args.details : ''
  const answer = gated ? ((args?.answer as HeldAnswer | null | undefined) ?? null) : null
  const waiting = gated && answer === null
  const request = gated ? heldRequest(details) : null

  return (
    <div
      // The state as a fact, for anything that needs to know which it is
      // without reading it back out of the colors.
      data-state={
        waiting
          ? 'gated'
          : answer
            ? answer.approved
              ? 'approved'
              : 'declined'
            : isError
              ? 'error'
              : pending
                ? 'pending'
                : 'done'
      }
      className={`mb-2 rounded-md border px-3 py-2 text-xs ${
        waiting
          ? 'border-amber-300 bg-surface-50 dark:border-amber-700/60 dark:bg-surface-800'
          : isError
            ? 'border-red-300 bg-red-50 dark:border-red-900 dark:bg-red-950/40'
            : 'border-surface-200 bg-surface-50 dark:border-surface-700 dark:bg-surface-800'
      }`}
    >
      <div className="flex items-start gap-2">
        {waiting ? (
          <ShieldQuestion
            className="mt-0.5 h-3.5 w-3.5 shrink-0 text-amber-600 dark:text-amber-400"
            aria-label="Waiting for approval"
            role="img"
          />
        ) : answer && !answer.approved ? (
          <Ban
            className="mt-0.5 h-3.5 w-3.5 shrink-0 text-surface-500 dark:text-surface-400"
            aria-label="Declined"
            role="img"
          />
        ) : answer ? (
          <Check
            className="mt-0.5 h-3.5 w-3.5 shrink-0 text-green-600 dark:text-green-400"
            aria-label="Approved"
            role="img"
          />
        ) : isError ? (
          <TriangleAlert
            className="mt-0.5 h-3.5 w-3.5 shrink-0 text-red-600 dark:text-red-400"
            aria-hidden
          />
        ) : pending ? (
          <LoaderCircle
            className="mt-0.5 h-3.5 w-3.5 shrink-0 animate-spin text-brand-600 dark:text-brand-400"
            aria-label="Running"
            role="img"
          />
        ) : (
          <Check
            className="mt-0.5 h-3.5 w-3.5 shrink-0 text-green-600 dark:text-green-400"
            aria-label="Done"
            role="img"
          />
        )}

        <div className="min-w-0 flex-1">
          {action ? (
            <>
              <p
                className={
                  pending
                    ? 'text-surface-500 dark:text-surface-400'
                    : 'text-surface-700 dark:text-surface-200'
                }
              >
                {action}
              </p>
              <span className="font-mono text-[11px] text-surface-500 dark:text-surface-500">
                {toolName}
              </span>
            </>
          ) : (
            <span className="font-mono text-surface-700 dark:text-surface-300">{toolName}</span>
          )}

          {children}

          {waiting && (
            <p className="mt-1 text-surface-700 dark:text-surface-300">
              Waiting for approval{request && <>: <span className="font-mono">{request}</span></>}
            </p>
          )}
          {answer && (
            <p className="mt-1 text-surface-700 dark:text-surface-300">
              {answer.approved ? 'Approved' : 'Declined'}
              {answer.by ? ` by ${answer.by}` : ''}
              {request && (
                <>
                  : <span className="font-mono">{request}</span>
                </>
              )}
            </p>
          )}

          {isError && (failure ?? details) && (
            <p className="mt-1 text-red-700 dark:text-red-300">
              {failure ?? errorMessage(details)}
            </p>
          )}
        </div>
      </div>
    </div>
  )
}
