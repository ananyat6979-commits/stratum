# The same system in Azure

On one machine, losing the machine stops everything, and DocMind's API and the database have no second copy. Here they do:

```mermaid
flowchart LR
    Person -->|HTTPS| P[Azure's proxy]
    subgraph Private network
        P --> A0[API copy 0] & A1[API copy 1]
        A0 & A1 --> G0[Gateway 0]
        A0 & A1 -. when gateway 0 is lost .-> G1[Gateway 1]
        G0 & G1 --> W0[Worker 0] & W1[Worker 1]
        A0 & A1 --> DB[(PostgreSQL)]
        DB -. every write .-> S[(Standby in another zone)]
    end
```

- [main.tf](main.tf) describes all of it: Container Apps for the programs, and Azure's managed PostgreSQL with a standby that takes over by itself. Only the API has a public address.
- [The workflow](../../.github/workflows/azure.yml) builds the images, creates everything, loads the library, runs the failure tests and deletes everything again.
- [faults.py](faults.py) breaks it while questions arrive: a worker, a gateway and an API copy are stopped, a new version of every part is rolled out, and the database is forced over to its standby.

No result has been recorded yet.

## Run it

You need an Azure account and this repository, or a fork of it.

1. Open [Azure's shell](https://shell.azure.com), choose Bash and run:

   ```sh
   curl -sL https://raw.githubusercontent.com/ananyat6979-commits/stratum/main/system/azure/setup.sh | bash
   ```

   For a fork, end the line with `| REPOSITORY=you/stratum bash`. [The script](setup.sh) makes one resource group and lets the repository's workflow work inside it, and nowhere else in the account. It takes about five minutes.
2. Its last line holds the names of what it made. Save that line as a repository secret called `AZURE`. No password is in it: GitHub signs a proof of which repository is asking, and Azure gives it rights for an hour.
3. Start the workflow under Actions, Azure, "Run workflow".

A run takes about two hours. Everything together costs about 1.30 US dollars an hour at Azure's list prices of December 2026 for Central India, and the last step deletes it. The registry with the images stays, at 5 dollars a month. To remove that too:

```sh
az group delete --name stratum-docmind
```

## Decisions

- **Workers and gateways listen on plain TCP ports.** Azure's HTTP proxy answers for a stopped app with a 404 of its own. The gateway would take that for the caller's mistake and pass it on instead of asking the other worker.
- **The database has no public address**, and the API signs in as a user without administrator rights. Only the job that creates the tables gets the administrator's password.
- **That job runs before the API of every new version starts**, so a version never meets tables that it does not know.
- **Uploaded files are on a shared drive**, because either copy of the API may be asked for a document that the other one received.
- **The model is inside the worker's image.** A new worker answers its first question seconds after it starts, without a download.

## Limits

- The gateways' logs of their decisions are lost when a gateway is replaced.
- Traces and metrics are not collected here. The tests measure what a caller sees.
- A worker that is replaced cuts off the answer that it is writing, and the gateway asks the other worker for it again. [On one machine](../README.md#update-it) the gateways are told first, so that no work is lost.
