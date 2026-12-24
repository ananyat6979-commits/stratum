# The same system in AWS

On one machine, losing the machine stops everything, and DocMind's API and the database have no second copy. Here every part has two, each in another zone, which is a data centre of its own:

```mermaid
flowchart LR
    Person -->|HTTPS| LB[Load balancer]
    LB --> A0 & A1
    subgraph Zone a
        A0[API copy] --> G0[Gateway 0]
        W0[Worker 0]
        DB[(PostgreSQL)]
    end
    subgraph Zone b
        A1[API copy] -.-> G1[Gateway 1]
        W1[Worker 1]
        S[(Standby)]
    end
    A1 --> G0
    A0 -. when gateway 0 is lost .-> G1
    G0 & G1 --> W0 & W1
    A0 & A1 --> DB
    DB -. every write .-> S
```

- The Terraform files describe all of it. [apps.tf](apps.tf) has the containers, which AWS runs without a server to look after (ECS on Fargate), and the load balancer. [data.tf](data.tf) has the managed PostgreSQL, whose standby takes over by itself, and the uploaded files. [network.tf](network.tf) says who may connect to whom.
- [The workflow](../../.github/workflows/aws.yml) builds the images, creates everything, loads the library, runs the failure tests and deletes everything again.
- [faults.py](faults.py) breaks it while questions arrive: a worker, a gateway and an API copy are stopped, a new version of every part is rolled out, the database is forced over to its standby, and at last the whole zone of the main database is cut off from the network.

No result has been recorded yet.

## Run it

You need an AWS account and this repository, or a fork of it.

1. Open [AWS's shell](https://console.aws.amazon.com/cloudshell) and run:

   ```sh
   curl -sL https://raw.githubusercontent.com/ananyat6979-commits/stratum/main/system/aws/setup.sh | bash
   ```

   For a fork, end the line with `| REPOSITORY=you/stratum bash`. [The script](setup.sh) makes a place for the images, one for Terraform's records, and two roles. One role is for the containers. The other lets the repository's workflow use the services that it needs, in one region. It cannot make users or roles, or change its own rights.
2. Its last line holds the names of what it made. Save that line as a repository secret called `AWS`. No password is in it: GitHub signs a proof of which repository is asking, and AWS gives it rights for four hours at most.
3. Start the workflow under Actions, AWS, "Run workflow".

Everything together costs about 0.40 US dollars an hour with the stand-ins and 0.55 with the real model, at AWS's list prices of December 2026 for Sydney. The last step deletes it. The images stay, at a few cents a month per gigabyte. To remove them too, with all that the script made, run the same line with `bash -s remove` at its end.

## Decisions

- **Nothing but the load balancer has a public address.** The networks of the programs and the database have no way to the internet at all, in or out. They reach the image registry, the secrets and the logs through private addresses of AWS.
- **The programs have no rights in AWS.** The database's administrator password goes only to the job that creates the tables. That job runs before the API of every new version starts, so a version never meets tables that it does not know.
- **A gateway or worker is found by name.** The name points to the running copy, and to the next one five seconds after a change. A load balancer in between would answer for a stopped worker with an error of its own, and the gateway decides from the worker's own answers.
- **The model is inside the worker's image.** A new worker needs no download from outside.
- **Uploaded files are on a shared drive**, because either copy of the API may be asked for a document that the other one received.
- **The certificate is made here.** One that every browser accepts needs a domain name. Whoever sends the questions gets a copy of it to compare with.

## Limits

- The gateways' logs of their decisions are lost when a gateway is replaced.
- Traces and metrics are not collected here. The tests measure what a caller sees.
- A worker that is replaced cuts off the answer that it is writing, and the gateway asks the other worker for it again. [On one machine](../README.md#update-it) the gateways are told first, so that no work is lost.
- Inside the private network the parts talk to each other without encryption, except to the database and the shared drive.
