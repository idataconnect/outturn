import { act, renderHook } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { ApiError, NetworkError } from './api'
import { loadHistory, pollEvents } from './chat'
import { heldEnding } from './heldEnding'
import { useChatRuntime } from './useChatRuntime'

// What the hook handed the runtime last: the messages the thread would draw.
let drawn: Array<{ metadata: { parts?: Array<{ type: string; text?: string }> } }> = []
vi.mock('@assistant-ui/react', () => ({
  useExternalStoreRuntime: (config: { messages: typeof drawn }) => {
    drawn = config.messages
    return {}
  },
}))

vi.mock('./chat', async (original) => ({
  ...(await original<typeof import('./chat')>()),
  sendMessage: vi.fn(),
  loadHistory: vi.fn(),
  pollEvents: vi.fn(() => new Promise(() => {})),
  cancelTurn: vi.fn(),
  retryTurn: vi.fn(),
}))

const history = { messages: [], cursor: 'c1' }

describe('a history load that fails', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    vi.useFakeTimers()
  })
  afterEach(() => {
    vi.useRealTimers()
  })

  it('says so, asks again, and follows the feed once it loads', async () => {
    vi.mocked(loadHistory)
      .mockRejectedValueOnce(new NetworkError('Could not reach the API.'))
      .mockResolvedValue(history as never)
    const { result } = renderHook(() => useChatRuntime('s1'))

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0)
    })
    expect(result.current.error).toBe('Could not reach the API.')
    expect(pollEvents).not.toHaveBeenCalled()

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000)
    })
    expect(loadHistory).toHaveBeenCalledTimes(2)
    expect(result.current.error).toBeNull()
    expect(pollEvents).toHaveBeenCalledWith('s1', 'c1', expect.anything())
  })

  it('is not asked again when the session is over', async () => {
    vi.mocked(loadHistory).mockRejectedValue(new ApiError(401, 'no'))
    const { result } = renderHook(() => useChatRuntime('s1'))

    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000)
    })
    expect(loadHistory).toHaveBeenCalledTimes(1)
    expect(result.current.error).toBeNull()
    expect(pollEvents).not.toHaveBeenCalled()
  })
})

describe('thinking heard twice', () => {
  beforeEach(() => {
    vi.clearAllMocks()
  })

  it('is written once', async () => {
    const reply = {
      id: 'a1',
      role: 'assistant',
      content: '',
      metadata: {},
      delta_next: 0,
      model: null,
      replies_to: null,
      absorbed_by: null,
      job_state: null,
    }
    vi.mocked(loadHistory).mockResolvedValue({ messages: [reply], cursor: 'c1' } as never)
    const batch = {
      cursor: 'c2',
      events: [{ id: 'e1', kind: 'chat.reasoning', payload: { message_id: 'a1', text: 'hm' } }],
    }
    // The same batch twice, as a replay would deliver it, then silence.
    vi.mocked(pollEvents)
      .mockResolvedValueOnce(batch as never)
      .mockResolvedValueOnce(batch as never)
      .mockImplementation(() => new Promise(() => {}))
    renderHook(() => useChatRuntime('s1'))

    await vi.waitFor(() => expect(pollEvents).toHaveBeenCalledTimes(3))
    await act(async () => {})
    expect(drawn[0].metadata.parts).toEqual([expect.objectContaining({ type: 'reasoning', text: 'hm' })])
  })
})

describe('earlier messages', () => {
  beforeEach(() => {
    vi.clearAllMocks()
  })

  const msg = (id: string) => ({
    id,
    role: 'user',
    content: id,
    metadata: {},
    delta_next: 0,
    created_at: '2026-10-29T00:00:00Z',
  })

  it('are offered only while the server holds more, and drawn before the newest page', async () => {
    vi.mocked(loadHistory)
      .mockResolvedValueOnce({ messages: [msg('m3'), msg('m4')], cursor: 'c1', has_more: true } as never)
      .mockResolvedValueOnce({ messages: [msg('m1'), msg('m2')], cursor: 'c0', has_more: false } as never)
    const { result } = renderHook(() => useChatRuntime('s1'))
    await act(async () => {})
    expect(result.current.loadEarlier).toBeDefined()

    await act(async () => {
      await result.current.loadEarlier!()
    })
    expect(loadHistory).toHaveBeenLastCalledWith('s1', 'm3')
    expect(drawn.map((m) => (m as unknown as { id: string }).id)).toEqual(['m1', 'm2', 'm3', 'm4'])
    expect(result.current.loadEarlier).toBeUndefined()
  })

  it('are not offered when the newest page is the whole conversation', async () => {
    vi.mocked(loadHistory).mockResolvedValue({ messages: [msg('m1')], cursor: 'c1' } as never)
    const { result } = renderHook(() => useChatRuntime('s1'))
    await act(async () => {})
    expect(result.current.loadEarlier).toBeUndefined()
  })
})

describe('the line over a held conversation', () => {
  beforeEach(() => {
    vi.clearAllMocks()
  })

  const capped =
    'The daily token cap for this workspace is reached: 535 tokens used today, of 500 allowed. ' +
    'It lifts at 00:00 UTC on Friday 1 January'
  const tokens = ' \u2014 it will automatically continue once more tokens are available.'
  const sorted = ' \u2014 it will carry on by itself once this is sorted.'

  async function line() {
    const { result } = renderHook(() => useChatRuntime('s1'))
    await vi.waitFor(() => expect(result.current.held).not.toBeNull())
    const held = result.current.held!
    return held.message + heldEnding(held)
  }

  // The same message either way: the ending follows the flag, not the words.
  it.each([
    [true, tokens],
    [false, sorted],
  ])('ends by what holds it when the hold arrives live (caps only: %s)', async (only, ending) => {
    vi.mocked(loadHistory).mockResolvedValue(history as never)
    vi.mocked(pollEvents)
      .mockResolvedValueOnce({
        cursor: 'c2',
        events: [
          {
            id: 'e1',
            kind: 'chat.held',
            payload: { message: capped, resumable: true, approval: null, asleep: null, capped_only: only },
          },
        ],
      } as never)
      .mockImplementation(() => new Promise(() => {}))
    expect(await line()).toBe(capped + ending)
  })

  it.each([
    [true, tokens],
    [false, sorted],
  ])('ends the same way after a reload (caps only: %s)', async (only, ending) => {
    vi.mocked(loadHistory).mockResolvedValue({ ...history, capped, capped_only: only } as never)
    vi.mocked(pollEvents).mockImplementation(() => new Promise(() => {}))
    expect(await line()).toBe(capped + ending)
  })

  const start = {
    id: 'e1',
    kind: 'chat.message',
    payload: { id: 'a1', role: 'assistant', content: '', metadata: {}, delta_next: 0, replies_to: 'u1' },
  }
  const hold = (payload: object) => ({
    id: 'e2',
    kind: 'chat.held',
    payload: { message: capped, resumable: true, capped_only: true, ...payload },
  })

  /** Loads a conversation already held as `loaded` says, delivers one batch,
   *  and returns the hold shown after it. */
  async function heldAfter(loaded: object, events: object[]) {
    vi.mocked(loadHistory).mockResolvedValue({ ...history, ...loaded } as never)
    let deliver!: (batch: unknown) => void
    vi.mocked(pollEvents)
      .mockImplementationOnce(() => new Promise((resolve) => (deliver = resolve as never)))
      .mockImplementation(() => new Promise(() => {}))
    const { result } = renderHook(() => useChatRuntime('s1'))
    await vi.waitFor(() => expect(result.current.held).not.toBeNull())
    await vi.waitFor(() => expect(deliver).toBeDefined())
    await act(async () => deliver({ cursor: 'c2', events }))
    await vi.waitFor(() => expect(pollEvents).toHaveBeenCalledTimes(2))
    return result.current.held
  }
  const byACap = { capped, capped_only: true }

  it('goes when a turn starts after the hold, with nobody having pressed anything', async () => {
    expect(await heldAfter(byACap, [start])).toBeNull()
  })

  it('goes when a turn is tried again after the hold', async () => {
    const retry = { id: 'e1', kind: 'chat.retry', payload: { message_id: 'a1', replies_to: 'u1' } }
    expect(await heldAfter(byACap, [retry])).toBeNull()
  })

  it('goes when the hold and the turn after it arrive together', async () => {
    expect(await heldAfter(byACap, [hold({}), start])).toBeNull()
  })

  it('stays when the turn started before the hold', async () => {
    expect(await heldAfter(byACap, [start, hold({})])).toMatchObject({ message: capped })
  })

  it('gives way to another hold taken after the turn started', async () => {
    const other = hold({ message: 'stopped by the operator', resumable: false, capped_only: false })
    expect(await heldAfter(byACap, [hold({}), start, other])).toMatchObject({
      message: 'stopped by the operator',
      resumable: false,
      cappedOnly: false,
    })
  })

  it('stays for a message that is not the start of a turn', async () => {
    const note = { ...start, payload: { ...start.payload, replies_to: null } }
    expect(await heldAfter(byACap, [note])).toMatchObject({ message: capped })
  })

  it('leaves an approval and a sleep that still apply', async () => {
    const approval = { id: 'i1' }
    expect(await heldAfter({ awaiting: approval }, [start])).toMatchObject({ approval })
    vi.clearAllMocks()
    const asleep = { until: '2027-01-02T00:00:00Z', reason: 'waiting' }
    expect(await heldAfter({ asleep }, [start])).toMatchObject({ asleep })
  })

  it('says to answer an approval, and to send a message after a stop', () => {
    const hold = { message: 'm', resumable: true, cappedOnly: true }
    expect(heldEnding({ ...hold, approval: {} as never })).toMatch(/as soon as somebody answers/)
    expect(heldEnding({ ...hold, resumable: false })).toMatch(/send a message/)
  })
})
