import type { Column } from './types';
import { sqlName } from './tableQuery';
import { isBinaryColumn, isJsonColumn, quoteStr } from './relations';

export type SearchMode = 'contains' | 'equals' | 'starts';

export interface TableSearch {
  text: string;
  /** Column to search in; empty = every column that can hold the text. */
  column: string;
  mode: SearchMode;
}

const isSpatial = (c: Column) => /^(geometry|point|linestring|polygon|multi\w+|geom\w*collection)\b/i.test(c.type);
const isTemporal = (c: Column) => /^(date|time|timestamp|datetime)\b/i.test(c.type);
const isText = (c: Column) => /char|text/i.test(c.type);

/** Columns whose value can be compared with typed text (not binary or spatial). */
export const searchableColumns = (columns: Column[]) => columns.filter((c) => !isBinaryColumn(c) && !isSpatial(c));

/** Skips number and date columns when the text cannot occur in them. */
function canHold(c: Column, text: string): boolean {
  if (c.numeric) return /^[\d.eE+-]+$/.test(text);
  if (isTemporal(c)) return /^[\d\s:.-]+$/.test(text);
  return true;
}

function columnCondition(c: Column, text: string, mode: SearchMode): string {
  // JSON compares case-sensitively, and a column in an older charset rejects letters
  // it cannot store; converting to utf8mb4 avoids both.
  // eslint-disable-next-line no-control-regex
  const convert = isJsonColumn(c) || (!c.numeric && !isTemporal(c) && /[^\x00-\x7f]/.test(text));
  const name = convert ? `CONVERT(${sqlName(c.name)} USING utf8mb4)` : sqlName(c.name);
  if (mode === 'equals') {
    // Plain `=` can use an index. Other types go through LIKE, so text that is not
    // a valid number or date matches nothing instead of being cast or rejected.
    if (c.numeric && /^-?\d+(\.\d+)?$/.test(text)) return `${name} = ${text}`;
    if (isText(c)) return `${name} = ${quoteStr(text)}`;
  }
  const escaped = text.replace(/[\\%_]/g, '\\$&');
  return `${name} LIKE ${quoteStr(`${mode === 'contains' ? '%' : ''}${escaped}${mode === 'equals' ? '' : '%'}`)}`;
}

/** SQL condition for a search, or null when there is nothing to search for or in. */
export function searchCondition(columns: Column[], s: TableSearch): string | null {
  const text = s.text.trim();
  if (!text) return null;
  const usable = searchableColumns(columns);
  if (s.column) {
    const c = usable.find((x) => x.name === s.column);
    return c ? columnCondition(c, text, s.mode) : null;
  }
  const holding = usable.filter((c) => canHold(c, text));
  const parts = (holding.length ? holding : usable).map((c) => columnCondition(c, text, s.mode));
  if (!parts.length) return null;
  return parts.length === 1 ? parts[0] : `(${parts.join(' OR ')})`;
}

/** Adds a condition to an existing filter without changing what the filter means. */
export function andFilter(base: string, cond: string): string {
  return base.trim() ? `(${base.trim()}) AND ${cond}` : cond;
}
