import { api } from './client';
import type {
  FunnelPeople,
  FunnelProperties,
  FunnelResult,
  SavedFunnel,
} from '../models';
import { toQuestion, type FunnelDefinition } from '../models/funnel';
import type { ViewEnvelope } from './overview';
import { toBody, type DateRangeValue } from '../models/date-range';

/** A funnel and the window it is asked about. */
export interface FunnelQuestion {
  definition: FunnelDefinition;
  win: DateRangeValue;
}

/**
 * A JSON body rather than a query string, so `toBody`, NOT `toParams`:
 * `FunnelReq.since_days` is an `i64`, and the string `toParams` emits for a
 * query string 422s in a JSON body.
 */
const funnelBody = ({ definition, win }: FunnelQuestion) => ({
  ...toQuestion(definition),
  ...toBody(win),
});

export async function computeFunnel(
  appId: string,
  q: FunnelQuestion,
): Promise<ViewEnvelope<FunnelResult>> {
  const { data } = await api.post<ViewEnvelope<FunnelResult>>(
    `/v1/apps/${appId}/funnel`,
    funnelBody(q),
  );
  return data;
}

/** Which bar the people are behind. */
export interface FunnelPeopleQuestion extends FunnelQuestion {
  /** Zero-based. */
  step: number;
  outcome: 'converted' | 'dropped';
  /** One breakdown value; `{ value: null }` is people without one. */
  segment?: { value: string | null };
}

export async function funnelPeople(
  appId: string,
  { step, outcome, segment, ...q }: FunnelPeopleQuestion,
): Promise<ViewEnvelope<FunnelPeople>> {
  const { data } = await api.post<ViewEnvelope<FunnelPeople>>(`/v1/apps/${appId}/funnel/people`, {
    funnel: funnelBody(q),
    step,
    outcome,
    segment,
  });
  return data;
}

/** Property names to offer. A suggestion list: any other name works too. */
export async function funnelProperties(appId: string): Promise<FunnelProperties> {
  const { data } = await api.get<FunnelProperties>(`/v1/apps/${appId}/funnel/properties`);
  return data;
}

export async function listSavedFunnels(appId: string): Promise<SavedFunnel[]> {
  const { data } = await api.get<SavedFunnel[]>(`/v1/apps/${appId}/funnels`);
  return data;
}

export interface SaveFunnelBody extends FunnelDefinition {
  name: string;
  description?: string;
}

export async function saveFunnel(appId: string, body: SaveFunnelBody): Promise<SavedFunnel> {
  const { data } = await api.post<SavedFunnel>(`/v1/apps/${appId}/funnels`, body);
  return data;
}

export async function updateFunnel(appId: string, id: string, body: SaveFunnelBody): Promise<void> {
  await api.patch(`/v1/apps/${appId}/funnels/${id}`, body);
}

export async function deleteFunnel(appId: string, id: string): Promise<void> {
  await api.delete(`/v1/apps/${appId}/funnels/${id}`);
}
