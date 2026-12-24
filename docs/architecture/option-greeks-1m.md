# The volatility and Greeks of every option, once a minute

Written 2026-12-24. Code: `crates/app/src/option_chain/greeks.rs` (the
numbers), `crates/app/src/option_chain/save.rs` (saving),
`crates/storage/src/option_greeks_persistence.rs` (the table).

It shows and saves. No paper order, risk check or strategy reads it.

## What each number is made from

| Input | What is used |
|---|---|
| Moment | The arrival of the contract's newest packet. Everything below belongs to it |
| Option price | The last trade if it is at most 5 seconds older than that packet; else halfway between buyer and seller, when the gap is no wider than the buyer's price (or two ticks); else none |
| Share or index price | The one held when that packet was read, not the one of now. If it had not traded for more than 60 seconds while shares trade (up to 15:30), there is no answer and `spot_paise` is empty. The reason is `spot_stopped`, or `no_spot` when it trades again before the minute is written |
| Time left | From that packet to the moment the contract stops trading, a year being 365 days |
| Interest | 10% a year (`[greeks] risk_free_rate`), used as `ln(1.10)` |
| Dividend | None |

The formula and the search are brutex's own code at its pinned commit. It gives
back the delta, gamma, theta and vega Dhan itself published for one real strike
(brutex's anchor), for the call and for the put.

## Reading the table

```sql
SELECT ts, contract, implied_volatility, delta, theta_per_day, quoted_at
FROM option_greeks_1m
WHERE ts IN today() AND contract LIKE 'NIFTY-%'
ORDER BY ts, contract;
```

- `ts` is the start of the minute, the same value `candles_1m` carries, so the
  two join on `ts, security_id, segment, feed`.
- **`quoted_at` can be after the minute ended**, by 2 seconds, or more when
  the machine is busy. A backtest that must not look ahead filters on
  `quoted_at`.
- `steps_from_money` is counted from the share or index price at the end of
  the minute; `spot_paise` is the price at `quoted_at`.
- No row: the contract sent nothing in that minute, or the row was not saved.
- `why_none` filled: a row without an answer, and why. Unknown numbers are
  empty, never 0.
- **15:30 to 15:45:** shares and indices have stopped and their options still
  trade, so these rows use the last price there was. Leave them out with
  `datediff('s', spot_traded_at, quoted_at) <= 60`.

## Size, disk and rupees

Worked out, not measured in production.

| What | Figure | Where it comes from |
|---|---|---|
| Rows a day | 8.6 million | 22,000 contracts x 390 minutes, the most there can be |
| Disk a day | 1.2 GB | 140 bytes a row (columns added up) |
| On the box at once | 2.4 GB, 2% of the 112 GB that 75% of 150 GB allows | Kept as long as `ticks`: today and the day before |
| One day in S3 | 0.36 GB | 42 bytes a row packed: 440,960 made-up rows through the real formula, gzip |
| S3 after one month / one year | 7.6 GB / 91 GB | 21 trading days a month |
| Rupees a month after one month / one year | about 4 / 50, GST included | 0.005 dollars a GB a month for Glacier Instant Retrieval (list price, assumed), 92.19 rupees a dollar |
| Extra server time | about 3 minutes a day, about 20 rupees a month | Assumed: 2 GB of text to export and pack after the close |

Rows start at 09:15; before it no option trades. So every contract every
minute is affordable and nothing is thinned out. Storing a contract that sent
nothing would only repeat its last row, so it is left out.

## Time

One contract takes 4 to 5 microseconds on the development machine and at most
75 tries of the formula (it is a search, not one step). 22,048 contracts took
69 to 102 thousandths of a second. That is once a minute on the chain's own
thread, in slices of 512 with a pause, on the background core; the thread that
receives prices has its own core and does none of it. Not measured on the
production server.

## Limits

- One interest rate and no future's price: call and put volatility of the same
  strike differ, and some deep calls get no answer.
- Far in the money one tick of the price is worth many points of volatility,
  so the volatility there is rough.
- On a contract's last day its last minute has no Greeks: the picture is made
  after the contract ended.
- In a Muhurat evening a stopped share or index price is not noticed.
- BSE options have no recorded closing time here, so no Greeks.
- If the database is down, 5 minutes are kept and tried again every minute,
  after the close too. Older minutes are lost and the log says how many; what
  still waits when the program stops is lost too. They can be worked out again
  roughly from `candles_1m`.
- A minute written after the day's export has run is not in that day's file.
