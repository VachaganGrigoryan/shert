# Networking and Compose

Native Compose uses Shert-managed VNET networking. Configure the host and run
`shert doctor --network bridge` before starting a project. Compose supports
service profiles, health checks, and dependency ordering. Prepared projects
can also start at boot through the package's optional `shert_projects` service.

- [Set up bridge networking and boot projects](https://github.com/VachaganGrigoryan/shert/blob/main/docs/INSTALL.md)
- [Run a Compose project and inspect service health](https://github.com/VachaganGrigoryan/shert/blob/main/docs/USAGE.md)
- [Check the stock Docker client and local socket coverage](https://github.com/VachaganGrigoryan/shert/blob/main/docs/M4-VALIDATION.md)
