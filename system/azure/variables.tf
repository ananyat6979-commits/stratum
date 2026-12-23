variable "resource_group" {
  type    = string
  default = "stratum-docmind"
}

variable "location" {
  type        = string
  description = "Where everything runs. New accounts may not use every region for PostgreSQL."
}

variable "name" {
  type        = string
  description = "What setup.sh called the registry and the storage account. The database gets it too, because all three need a name that is unique in Azure."
}

variable "image_tag" {
  type        = string
  description = "The commit that the images were built from."
}

variable "stand_in" {
  type        = bool
  default     = false
  description = "Use workers of known speed instead of model servers, for exact failure tests."
}

variable "model" {
  type    = string
  default = "qwen2.5:0.5b"
}

variable "database_size" {
  type        = string
  default     = "GP_Standard_D2ds_v5"
  description = "A standby needs a General Purpose size."
}

variable "database_standby" {
  type    = string
  default = "ZoneRedundant"
  validation {
    condition     = contains(["ZoneRedundant", "SameZone", "none"], var.database_standby)
    error_message = "Use ZoneRedundant, SameZone or none."
  }
}
