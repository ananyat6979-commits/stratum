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
  default     = "db.t4g.micro"
  description = "The free plan has db.t3.micro and db.t4g.micro."
}

variable "database_standby" {
  type        = bool
  default     = true
  description = "Keep a second copy of the database in the other zone."
}
