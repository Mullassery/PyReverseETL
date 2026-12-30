# What the four products agree on

Written in PyReverseETL and copied unchanged to Squid-CRM, PyCustomerHub and PyOutreach. Edit it there, then:

```bash
python3 schemas/shared/check.py --seal
python3 schemas/shared/check.py --copy-to ../PyCustomerHub ../Squid-CRM ../PyOutreach
python3 schemas/shared/check.py . ../PyCustomerHub ../Squid-CRM ../PyOutreach
```

| File | |
|---|---|
| `customer.identity.v1.json` | Who a customer is, and what other systems call them |
| `event.v1.json` | Something happened |
| `engagement.event.v1.json` | What became of a message or conversation |
| `feed.v1.json` | How a product publishes its events for PyReverseETL to fetch |
| `response.v1.json` | Every answer under `/api/v1/` |
| `events.json` | Who makes each event, and who may listen |
| `ownership.json` | Who owns what |
| `check.py` | Checks a repository, or several together |

Within `1.x`, fields and event types are only added. Receivers ignore what they do not know, and keep an `event_id` once.
