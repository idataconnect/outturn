import { render, screen } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { describe, expect, it, vi } from 'vitest'

import AgentActivity from './AgentActivity'

vi.mock('../lib/session', () => ({
  useSession: () => ({
    status: 'authenticated',
    session: { authorities: ['sessions:read', 'agents:read'] },
  }),
}))

vi.mock('../lib/chat', () => ({
  listAgents: vi.fn(async () => [{ id: 'a1', name: 'Front desk', enabled: true }]),
  agentActivity: vi.fn(async () => [
    { agent_id: 'a1', running: 0, queued: 0, waiting: 2, last_active_at: null, live_session_id: null },
  ]),
}))

describe('the agents at work', () => {
  // A parked turn may be held by a token cap or a sleep, not only an approval.
  it('calls a held agent paused, whatever holds it', async () => {
    const { container } = render(
      <MemoryRouter>
        <AgentActivity />
      </MemoryRouter>,
    )
    // The headline and the legend count agents, and the row its turns.
    expect(await screen.findAllByText(/1 paused/)).toHaveLength(2)
    expect(screen.getByText(/2 paused/)).toBeInTheDocument()
    expect(screen.getByLabelText('Paused')).toBeInTheDocument()
    expect(container.innerHTML).not.toMatch(/approval|waiting/i)
  })
})
