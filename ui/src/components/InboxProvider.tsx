import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react'

import { countActionItems, listActionItems, type ActionItem } from '../lib/actions'
import { isAbort } from '../lib/api'
import { InboxContext } from '../lib/inbox'

/** The least time between two reads, however quickly the first came back. */
const MIN_INTERVAL_MS = 1_000

/** How soon an inbox holding a gathering approval reads again. */
const GATHERING_RECHECK_MS = 2_000

/**
 * Follows the reader's queue for as long as they are signed in.
 *
 * The server parks each request until something concerning them lands --
 * raised, answered by a colleague, woken -- and answers with the queue as it
 * stands, so an item somebody else settled leaves this list without anybody
 * reloading. The count is read beside it, because the list is one page and the
 * badge must not stop at fifty.
 *
 * A change landing in the moment between one poll returning and the next being
 * sent waits for the next timeout, twenty-five seconds at most: the queue is a
 * set with no cursor to catch up from. Settling something here refreshes at
 * once, which covers the case that matters -- the reader's own answer.
 */
export default function InboxProvider({ children }: { children: ReactNode }) {
  const [items, setItems] = useState<ActionItem[]>([])
  const [count, setCount] = useState({ count: 0, capped: false })
  const [loaded, setLoaded] = useState(false)
  const nudge = useRef<AbortController | null>(null)
  /** Set by `refresh`, so a read wanted at once is not parked instead -- the
   *  abort alone misses when nothing is in flight to cut short. */
  const wanted = useRef(false)
  /** Whether the last read held an approval whose turn is still running. */
  const gathering = useRef(false)

  useEffect(() => {
    let stopped = false
    // Every start reads at once. Left to the ref's initial value, a remount --
    // StrictMode runs this twice in development -- found it already spent by
    // the first run, parked on its first read, and showed "Loading…" until
    // the long poll timed out.
    wanted.current = true

    async function read(wait: boolean) {
      const controller = new AbortController()
      nudge.current = controller
      const page = await listActionItems({ wait, signal: controller.signal })
      const counted = await countActionItems()
      if (stopped) return
      setItems(page.items ?? [])
      setCount(counted)
      setLoaded(true)
      gathering.current = (page.items ?? []).some((i) => i.payload.gathering === true)
    }

    void (async () => {
      while (!stopped) {
        const started = Date.now()
        // While an approval is still gathering its turn's requests, read
        // again shortly rather than park: the announcement that it became
        // answerable can land between two long polls, and missed it waited
        // out the whole poll with its buttons disabled.
        if (gathering.current && !wanted.current) {
          await new Promise((r) => setTimeout(r, GATHERING_RECHECK_MS))
          if (stopped) return
          wanted.current = true
        }
        const now = wanted.current
        wanted.current = false
        try {
          await read(!now)
          // A parked request should take seconds. One that came back at once --
          // the API shutting down, a proxy answering for it -- is not asked
          // again straight away, or this becomes a loop as fast as the network.
          const spent = Date.now() - started
          if (spent < MIN_INTERVAL_MS) {
            await new Promise((r) => setTimeout(r, MIN_INTERVAL_MS - spent))
          }
        } catch (e) {
          if (stopped) return
          // Cut short on purpose by `refresh`, which has asked for a read at
          // once: go round again.
          if (isAbort(e)) continue
          // Anything else -- the API restarting, a dropped connection -- is
          // waited out rather than retried in a tight loop.
          await new Promise((r) => setTimeout(r, 5_000))
        }
      }
    })()

    return () => {
      stopped = true
      nudge.current?.abort()
    }
  }, [])

  // Asks for a read at once, abandoning the parked request if there is one; the
  // loop reads, then parks again.
  const refresh = useCallback(() => {
    wanted.current = true
    nudge.current?.abort()
  }, [])

  const value = useMemo(
    () => ({ items, count: count.count, capped: count.capped, loaded, refresh }),
    [items, count, loaded, refresh],
  )
  return <InboxContext.Provider value={value}>{children}</InboxContext.Provider>
}
