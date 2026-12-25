# The same system on Kubernetes

[On one machine](../README.md), losing the machine stops everything. Here the system runs on three, and no two copies of a part share one:

```mermaid
flowchart LR
    Person --> LB[Load balancer]
    LB --> A0 & A1
    subgraph Machine 1
        A0[API copy]
        G0[Gateway 0]
        S1[(Database standby)]
    end
    subgraph Machine 2
        A1[API copy]
        W0[Worker 0]
        S2[(Database standby)]
    end
    subgraph Machine 3
        G1[Gateway 1]
        W1[Worker 1]
        DB[(Main database)]
    end
    A0 & A1 --> G0
    A0 & A1 -. when gateway 0 is lost .-> G1
    G0 & G1 --> W0 & W1
    A0 & A1 --> DB
    DB -. every write .-> S1 & S2
```

Kubernetes decides which machine runs what, so this is only one way it can look.

- [base](base) is the system with a real model. [stand-in](stand-in) is the same with workers that run no model, to test the software and not the CPU.
- [start.sh](start.sh) starts it on your computer. Every machine is a container there ([kind](https://kind.sigs.k8s.io)). That shows what happens when one disappears. It does not show how real networks and drives behave.
- [faults.py](faults.py) breaks it while questions arrive.
- [The workflow](../../.github/workflows/kubernetes.yml) does both on GitHub's computers, for every pull request that changes this system.

## What happens when something breaks

Measured twice on GitHub's free computer, whose 4 CPUs all machines share. The workers were stand-ins that take half a second for an answer. The system held 16 questions a second (1,184 of 1,184 answered, 95% within 1.2 seconds) and refused some at 20. During the tests 5.6 arrived per second. The table adds up both runs, and gives the time of the slower one.

| Taken away | Answered | Refused | Failed | Trouble lasted |
| --- | --- | --- | --- | --- |
| One worker, one gateway or one copy of the API | 4,086 of 4,086 | 0 | 0 | |
| Nothing, but every part gets a new version | 3,416 of 3,416 | 0 | 0 | |
| The main database | 1,291 of 1,362 | 71 | 0 | 4.3 s |
| The machine with the main database, emptied for repairs | 2,692 of 2,766 | 74 | 0 | 6.5 s |
| Another machine, switched off | 2,038 of 2,062 | 0 | 24 | 3.9 s |
| The machine with the main database, switched off | 1,907 of 2,766 | 839 | 20 | 80.3 s |

The last three miss [targets that I had set before](../../docs/postmortems/2026-12-22-one-worker-down.md#results). When the machine was emptied, 36 of the 74 refusals took one to four seconds instead of under one, because the questions waited for a database that was closing. When a machine was switched off, just under 99% of the accepted questions were answered. And without the main database it took up to 80 seconds instead of 30 until questions were answered again.

- **A machine that disappears takes the answers with it that it was working on.** 17 of the 24 questions were at its copy of the API. The other seven were sent there in the four seconds before the load balancer noticed.
- **Asking once more helps.** In the second run every failed question was asked again after three seconds, as DocMind's page now does by itself. All six that were lost with another machine then got their answer, at most seven seconds after they had first been asked. The nine that were lost with the main database's machine were refused, because the database was still away.
- **A main database that disappears with its machine is missed for more than a minute.** Kubernetes gives a silent machine up after 40 to 55 seconds. Then the operator waits another 15, until the old main database's lease has run out. Without that wait there could be two main databases, and what one of them stored would be lost. So I left both waits as they are. Meanwhile nearly all questions are refused within milliseconds.

The release test found a fault in DocMind. The first time it lost two of 1,290 questions. A step before every release updates the tables, and it locked one after the other while questions locked them in a different order. PostgreSQL ended one side to resolve that. DocMind now [leaves unchanged tables alone and locks the others all at once](https://github.com/ananyat6979-commits/DocMind/blob/main/docs/POSTGRES_DEPLOYMENT.md#releases-while-questions-arrive).

With a real model, Qwen2.5 0.5B on the same 4 CPUs, all 15 questions were answered at one to three a minute. [Raw results](../results/kubernetes)

## Run it

You need Docker, [kind](https://kind.sigs.k8s.io), kubectl, [uv](https://docs.astral.sh/uv/), jq, openssl, 12 GB of memory and 30 GB of disk. The first start takes about ten minutes.

```sh
system/kubernetes/start.sh stand-in
uv run system/kubernetes/faults.py --rates 4 8 12 16 20 --step-seconds 40 --out faults.json
```

The last line of `start.sh` says where the system is and with which key. Leave out `stand-in` for a real model. To remove all of it:

```sh
docker rm -f stratum-load-balancer; kind delete cluster --name stratum
```

## Decisions

- **Workers and gateways keep their names.** They are StatefulSets, so `worker-0` is `worker-0` again after a restart. Kubernetes could spread the questions over all workers by itself, but it does not know how busy each one is. The gateway does, so it has to see each worker, not one address for all.
- **An update replaces one copy at a time** and waits ten seconds before the next, so that both gateways see the new worker before the other one stops. The API gets a new copy before an old one goes.
- **A lost machine is noticed twice.** Kubernetes waits 40 to 55 seconds before it gives a machine up. The gateways and the load balancer ask every few seconds, and send questions elsewhere long before that.
- **An operator runs the database** ([CloudNativePG](https://cloudnative-pg.io)). There are three copies, and a write counts when two of them have it. So one can be lost with nothing that was confirmed, and the operator only makes a copy the main one if it has every confirmed write.
- **The tables are made before the API starts**, by a step with the administrator's password. The API itself never gets that password.
- **Nobody may do more than needed.** Nothing runs as root or can ask for rights over its machine. The [policies](base/access.yaml) say who may connect to whom, and block the rest.
- **Uploaded files are on a drive that all machines reach**, because either copy of the API may be asked to read what the other one received.

## Limits

- A worker or gateway on a lost machine is not started somewhere else until the machine is back or removed. Kubernetes cannot know whether the old copy still runs, and never runs two with the same name. The other worker and gateway carry the load alone until then.
- A question that is being answered on a lost machine is lost with it, and so are those that the load balancer sends there before it notices. Here they failed at once, because a killed container still closes its connections. A real machine without power does not, so there they would wait until a time limit ends them.
- Passwords are Kubernetes secrets, made by `start.sh`. A company would keep them in a vault.
- A gateway writes its log of choices to a drive that disappears with it. [On one machine](../README.md) the log stays.
- Traces, metrics and the dashboard are not started here. The tests measure what a caller sees.
