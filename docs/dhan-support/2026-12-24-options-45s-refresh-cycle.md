# Most NSE option contracts are updated only about once every 45 seconds on the Live Market Feed — New Ticket (please assign)

**To:** Dhan API Support
**From:** Parthiban Subramanian
**Subject:** New Ticket — Live Market Feed: about 12,000 option contracts get updates only every ~40–54 s, so 13.6% of new option trades reach us more than 10 s late
**Date:** 2026-12-24

---

Hi Dhan API Support team,

On the Live Market Feed about 600 to 700 option contracts at a time update about one to two times a second. All other option contracts we subscribe, including at-the-money options of RELIANCE and SBIN, send nothing for about 40 to 54 seconds, then two packets (usually less than 5 seconds apart), then nothing again. Which contracts are fast is changed at the start of each clock minute. We would like to know where this rule comes from and how to get faster updates.

| Field | Value |
|---|---|
| Client ID | `1106656882` |
| Name | Parthiban Subramanian |
| UCC | `NWXF17021Q` |
| Date of incident | 2026-12-24 (full session). The same pattern is in our recordings of 3 Nov, 18 Nov, 1, 15, 21, 22 and 23 Dec 2026 |
| Time of incident | 09:15:00–15:30:00 IST |

---

## What we tested / observed

Five Live Market Feed connections, version 2, Full packet (response code 8) for `NSE_FNO`. 864 stocks and indices are on the first connection, together with a second copy of 1,000 of the option contracts; 20,000 option contracts are on the other four (5,000 each: 19,757 at 09:08 IST, 243 more by 09:16 IST); every option contract that sent a packet at 11:22–11:27 IST expires on 29 Dec 2026. We record every packet the moment it is read from the socket, before any processing. Delay = arrival time minus Last Trade Time (LTT). A "new trade" is a packet whose cumulative volume is higher than the previous packet of that contract.

| Contract | SecurityId | Packets, 11:22:42–11:27:11 IST (269 s) | Outcome |
|---|---|---|---|
| `NIFTY-29Dec2026-25400-CE` | `64019` | 323 | streams |
| `HDFCBANK-29Dec2026-860-CE` | `117144` | 475 | streams |
| `RELIANCE-29Dec2026-1230-CE` | `132648` | **11** | about every 45 s, although 415 lots traded in that time |
| `SBIN-29Dec2026-1090-CE` | `137214` | **12** | about every 44 s, although 271 lots traded |
| `YESBANK-29Dec2026-19-CE` | `153701` | **12** | about every 46 s, although 92 lots traded |
| `IDEA-29Dec2026-11-CE` | `100466` | **12** | about every 46 s, although 45 lots traded |

**URL used:**

```
wss://api-feed.dhan.co?version=2&token=[removed]&clientId=1106656882&authType=2
```

**Request JSON (one of the option batches, at most 100 instruments each; list shortened):**

```json
{
  "RequestCode": 21,
  "InstrumentCount": 2,
  "InstrumentList": [
    {"ExchangeSegment": "NSE_FNO", "SecurityId": "132648"},
    {"ExchangeSegment": "NSE_FNO", "SecurityId": "137214"}
  ]
}
```

**Error / response captured:** none. The connections stay up all day and no disconnect code is sent. The packets are simply far apart.

**Whole day, new trades only (09:15–15:30 IST):**

| Segment | New trades | Median delay | More than 2.5 s | More than 10 s | More than 30 s |
|---|---|---|---|---|---|
| Options (`NSE_FNO`) | 2,981,438 | 0.95 s | 20.91% | **13.59%** | **4.24%** |
| Stocks (`NSE_EQ`) | 4,009,085 | 0.83 s | 0.01% | 0.00% | 0.00% |

---

## Key observation

**The packet is not slow on the way; it is not sent.** Of 405,305 option trades that reached us more than 10 s late, in 405,200 (99.97%) no packet at all for that contract arrived between the trade and the late packet. In 95% of them the previous packet was 30–60 s earlier. The late packet then carries up-to-date values.

Consecutive packets of one contract, `RELIANCE-29Dec2026-1230-CE` (SecurityId `132648`). It is subscribed on two of our connections; each packet arrived on both within 3 ms and is listed once:

| Arrived (IST) | Last Trade Time | Delay | Cumulative volume | Since previous packet |
|---|---|---|---|---|
| `11:23:17.361097` | 11:23:15 | 2.361 s | 4,298,000 | 3.1 s |
| `11:24:02.703389` | 11:24:02 | 0.703 s | 4,392,000 | **45.3 s** (188 lots traded, nothing sent) |
| `11:24:05.640728` | 11:24:02 | 3.641 s | 4,392,000 | 2.9 s |
| `11:24:50.041387` | 11:24:39 | **11.041 s** | 4,429,500 | **44.4 s** |
| `11:24:53.105216` | 11:24:52 | 1.105 s | 4,430,500 | 3.1 s |
| `11:25:36.680960` | 11:25:34 | 2.681 s | 4,445,500 | **43.6 s** |
| `11:25:40.187399` | 11:25:34 | 6.187 s | 4,445,500 | 3.5 s |
| `11:26:23.346271` | 11:26:22 | 1.346 s | 4,473,000 | **43.2 s** |

Four more things that may help you find it:

| What | Measured |
|---|---|
| The same contract changes speed | `132648` sent about 2 packets a second from 11:14:02 to 11:16:01 IST, then fell back to the ~45 s cycle, on the same connection, with no action from us |
| **The fast group is changed at the start of each clock minute** | At 11:00–11:22 IST, 1,258 of 1,769 fast spells (71%) began in the first 4 seconds of a clock minute, where 7% would be expected by chance. The spells last about 60, 120, 180 or 240 s; half of them end within 2 minutes. About 45 to 90 contracts join and a similar number leave every minute. We see the same on 23 Dec 2026 |
| The slow cycle moves through contracts in SecurityId order | in one 44 s cycle (8,134 refreshes), 89% of consecutive refreshes went to a higher SecurityId; several such sweeps seem to run at the same time |
| The total is nearly constant | 1,200–1,480 option packets a second in every 5 minutes of the day, for about 12,700 active contracts. In any one minute about 560 to 700 contracts stream (checked at 09:28–09:41, 11:00–11:22, 13:48–14:11 and 15:20–15:40) |

The cycle was about 54 s at 09:15–09:45 and about 41 s after 12:00. At 11:20 IST on other days it was 31.7 s (3 Nov), 38.4 s (18 Nov), 26.7 s (1 Dec), 33.9 s (15 Dec), 36.7 s (21 Dec), 35.5 s (22 Dec) and 46.3 s (23 Dec).

---

## What works on the same account / same minute

| Check | Status | Evidence |
|---|---|---|
| Stocks and indices, `api-feed.dhan.co` | Streaming | 4,009,085 new stock trades, 99.99% inside 2.5 s |
| NIFTY and BANKNIFTY options near the money, same connections | Streaming | at 11:22–11:27 IST all 52 contracts from 6 strikes below to 6 strikes above the money streamed. Over the whole day none of the 913,285 new trades in these 52 contracts was more than 10 s late |
| The same contract on two connections | Identical | 997 contracts are subscribed on two of our connections. All 1,028 late trades of these contracts at 11:22–11:27 IST arrived on both, half of them within 0.83 ms and all within 20 ms. So one slow connection is not the cause |

---

## Verbatim rows from our database (for tracing)

Arrival time, Last Trade Time (both IST, written with a Z), contract, last price, cumulative volume, total buy quantity, total sell quantity:

```
"2026-12-24T11:24:05.640728Z","2026-12-24T11:24:02.000000Z","RELIANCE-29Dec2026-1230-CE",9.05,4392000,3201500,580000
"2026-12-24T11:24:50.041387Z","2026-12-24T11:24:39.000000Z","RELIANCE-29Dec2026-1230-CE",8.95,4429500,3188000,589000
"2026-12-24T11:25:40.187399Z","2026-12-24T11:25:34.000000Z","RELIANCE-29Dec2026-1230-CE",9.05,4445500,3216000,608500
```

---

## Requests to Dhan engineering

1. **Is this refresh cycle made by the exchange broadcast you receive, or by your own feed servers?** Please check SecurityId `132648` between 11:23:17 and 11:24:02 IST on 2026-12-24: 188 lots traded and no packet was sent.
2. **What rule picks, at the start of each minute, which contracts stream (about one to two packets a second) and which wait for the ~45 s cycle?** For example, why did SecurityId `132648` stream only from 11:14:02 to 11:16:01 IST? Trading volume alone does not explain it: the same contract traded 415 lots from 11:22:42 to 11:27:11 IST and was on the slow cycle. Can we choose the contracts ourselves?
3. **Does the number of contracts we subscribe, the number of connections, or the packet type (Ticker, Quote or Full) change this for client ID `1106656882`?** If we subscribe fewer contracts, will each one update faster?
4. **Do the 20-level and 200-level depth feeds, or the market quote API, give fresher values for a contract that is on the slow cycle?**
5. **Is there a plan or product that sends every trade, or at least every contract about once a second?**
6. **Why does the cycle length change from day to day** (26.7 s on 1 Dec, 46.3 s on 23 Dec)?

## A second, separate question: GIFT Nifty sends no live prices

We subscribe SecurityId `5024` (`GIFTNIFTY`, `IDX_I`) in the same way, on the same connection, as the other 119 NSE indices in your instrument list. Those 119 all stream through the day (India VIX, SecurityId `21`: 48,512 price rows on 2026-12-24).

| Date | Packets stored for SecurityId `5024` in the whole session |
|---|---|
| 2026-12-22 | 1 |
| 2026-12-23 | 1 |
| 2026-12-24 | 2; the first arrived at `08:31:08.846968` IST with last price 25522.0 and no usable trade time |

7. **Is GIFT Nifty streamed on the Live Market Feed for client ID `1106656882`?** If yes, which segment and SecurityId should we use? If not, is there a plan that includes it?

---

We can send every packet for any SecurityId and time window you name, with microsecond arrival times, and can run a test with fewer contracts or another packet type during market hours. This blocks us from using most stock options for short-term decisions, so we would like to move forward soon.

Thank you,
**Parthiban Subramanian**
Client ID: `1106656882`
